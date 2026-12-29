//! OPT-X64 S1 VRA under the engine's own configuration (`x64_config()` with `nzcv_carrier` on
//! and off, `vra` true and false), in `mmx_engine.rs` style:
//! 1. 9-, 12-, and 14-live-YMM kernels against the interpreter.
//! 2. Mid-body page fault with dirty YMM uppers resident in `v18..v23` against the interpreter.
//! 3. MMXLOOP / LOOPSTEADY interaction: >8 live values across YMM and MMX entering an 8-MMX
//!    self-loop (both normal execution and a fault inside the loop), verifying `MMX_STEADY_HEADS`
//!    and `MMX_LOOP_HEADS` engage with zero retries.
//! 4. Thread suspend at a 10-YMM self-loop head (`ycache_loop`) under `vra=true`.

use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{
    Config, JitThread, LOOP_STEADY, MMX_LOOP_HEADS, MMX_STEADY_HEADS, MMX_WARM_HEADS, MMXR_RETRIES,
    SAFE_POINT, STATEMAP_RETRIES, SharedJit, X87_F64_RUNS, YCACHE_LOOP_HEADS, YWB_RETRIES,
    block_words, fault, set_statemap_check, smc,
};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode, x87};

fn engine_vra_configs() -> [(&'static str, Config); 4] {
    let base = vmmate_xtajit::x64_config();
    [
        (
            "engine-vra-off",
            Config {
                nzcv_carrier: true,
                vra: false,
                ..base
            },
        ),
        (
            "engine-vra-on",
            Config {
                nzcv_carrier: true,
                vra: true,
                ..base
            },
        ),
        (
            "engine-vra-on-nocarr",
            Config {
                nzcv_carrier: false,
                vra: true,
                ..base
            },
        ),
        (
            "engine-vra-on-nosteady",
            Config {
                nzcv_carrier: true,
                vra: true,
                loop_steady: false,
                ..base
            },
        ),
    ]
}

const KERNEL_9_YMM: &str = "\
    mov $4,%ecx; \
    vmovdqu 0x00(%rsi),%ymm0; vmovdqu 0x20(%rsi),%ymm1; vmovdqu 0x40(%rsi),%ymm2; \
    vmovdqu 0x60(%rsi),%ymm3; vmovdqu 0x80(%rsi),%ymm4; vmovdqu 0xa0(%rsi),%ymm5; \
    vmovdqu 0xc0(%rsi),%ymm6; vmovdqu 0xe0(%rsi),%ymm7; vmovdqu 0x100(%rsi),%ymm8; \
1:  vpaddw %ymm1,%ymm0,%ymm0; vpsubw %ymm2,%ymm1,%ymm1; vpabsw %ymm1,%ymm1; \
    vpermq $0x4e,%ymm2,%ymm2; vpblendw $0xaa,%ymm3,%ymm2,%ymm2; \
    vpmaddubsw %ymm8,%ymm3,%ymm3; vpshufb %ymm8,%ymm4,%ymm4; \
    vpackssdw %ymm5,%ymm4,%ymm4; vphaddw %ymm6,%ymm5,%ymm5; \
    vpaddw %ymm7,%ymm6,%ymm6; vpsubw %ymm0,%ymm7,%ymm7; \
    vpaddw %ymm4,%ymm8,%ymm8; \
    dec %ecx; jnz 1b; \
    vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm1,0x20(%rdi); vmovdqu %ymm2,0x40(%rdi); \
    vmovdqu %ymm3,0x60(%rdi); vmovdqu %ymm4,0x80(%rdi); vmovdqu %ymm5,0xa0(%rdi); \
    vmovdqu %ymm6,0xc0(%rdi); vmovdqu %ymm7,0xe0(%rdi); vmovdqu %ymm8,0x100(%rdi)";

const KERNEL_12_YMM: &str = "\
    mov $4,%ecx; \
    vmovdqu 0x00(%rsi),%ymm0; vmovdqu 0x20(%rsi),%ymm1; vmovdqu 0x40(%rsi),%ymm2; \
    vmovdqu 0x60(%rsi),%ymm3; vmovdqu 0x80(%rsi),%ymm4; vmovdqu 0xa0(%rsi),%ymm5; \
    vmovdqu 0xc0(%rsi),%ymm6; vmovdqu 0xe0(%rsi),%ymm7; vmovdqu 0x100(%rsi),%ymm8; \
    vmovdqu 0x120(%rsi),%ymm9; vmovdqu 0x140(%rsi),%ymm10; vmovdqu 0x160(%rsi),%ymm11; \
1:  vpalignr $4,%ymm1,%ymm0,%ymm0; vpalignr $8,%ymm2,%ymm1,%ymm1; \
    vpmaddubsw %ymm11,%ymm2,%ymm2; vpmulhrsw %ymm10,%ymm3,%ymm3; \
    vpaddw %ymm4,%ymm3,%ymm3; vpsubw %ymm5,%ymm4,%ymm4; \
    vperm2i128 $0x21,%ymm6,%ymm5,%ymm5; vpaddw %ymm7,%ymm6,%ymm6; \
    test $1,%ecx; jz 2f; \
    vpaddw %ymm8,%ymm7,%ymm7; vpsubw %ymm9,%ymm8,%ymm8; jmp 3f; \
2:  vpsubw %ymm8,%ymm7,%ymm7; vpaddw %ymm9,%ymm8,%ymm8; \
3:  vpackuswb %ymm10,%ymm9,%ymm9; vpaddw %ymm11,%ymm10,%ymm10; \
    vpaddw %ymm0,%ymm11,%ymm11; \
    dec %ecx; jnz 1b; \
    vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm5,0x20(%rdi); vmovdqu %ymm7,0x40(%rdi); \
    vmovdqu %ymm8,0x60(%rdi); vmovdqu %ymm9,0x80(%rdi); vmovdqu %ymm11,0xa0(%rdi)";

const KERNEL_14_YMM: &str = "\
    vmovdqu 0x00(%rsi),%ymm0; vmovdqu 0x20(%rsi),%ymm1; vmovdqu 0x40(%rsi),%ymm2; \
    vmovdqu 0x60(%rsi),%ymm3; vmovdqu 0x80(%rsi),%ymm4; vmovdqu 0xa0(%rsi),%ymm5; \
    vmovdqu 0xc0(%rsi),%ymm6; vmovdqu 0xe0(%rsi),%ymm7; vmovdqu 0x100(%rsi),%ymm8; \
    vmovdqu 0x120(%rsi),%ymm9; vmovdqu 0x140(%rsi),%ymm10; vmovdqu 0x160(%rsi),%ymm11; \
    vmovdqu 0x180(%rsi),%ymm12; vmovdqu 0x1a0(%rsi),%ymm13; \
    vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm1,%ymm1; vpaddd %ymm3,%ymm2,%ymm2; \
    vpaddd %ymm4,%ymm3,%ymm3; vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm6,%ymm5,%ymm5; \
    vpaddd %ymm7,%ymm6,%ymm6; vpaddd %ymm8,%ymm7,%ymm7; vpaddd %ymm9,%ymm8,%ymm8; \
    vpaddd %ymm10,%ymm9,%ymm9; vpaddd %ymm11,%ymm10,%ymm10; vpaddd %ymm12,%ymm11,%ymm11; \
    vpaddd %ymm13,%ymm12,%ymm12; vpaddd %ymm0,%ymm13,%ymm13; \
    vaddps 0x1c0(%rsi),%ymm0,%ymm0; vmulpd 0x1e0(%rsi),%ymm2,%ymm2; \
    vfmadd231ps %ymm4,%ymm6,%ymm8; vpxor %ymm10,%ymm12,%ymm12; \
    vpaddd %ymm13,%ymm11,%ymm11; vpsubd %ymm9,%ymm7,%ymm7; \
    vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm2,0x20(%rdi); vmovdqu %ymm7,0x40(%rdi); \
    vmovdqu %ymm8,0x60(%rdi); vmovdqu %ymm11,0x80(%rdi); vmovdqu %ymm12,0xa0(%rdi); \
    vmovdqu %ymm13,0xc0(%rdi)";

fn mk_state(rng: &mut Rng) -> (CpuState, Vec<u8>) {
    let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
    let snap = testkit::random_snap(rng, data.len() as u64);
    let mut c = snap.to_cpu(0);
    for k in 0..16 {
        c.xmm[k] = [rng.u64(), rng.u64()];
        c.ymmh[k] = [rng.u64(), rng.u64()];
    }
    for k in 0..8u8 {
        x87::mmx_set(&mut c, k, rng.u64());
    }
    (c, data)
}

fn run_window(
    code: &[u8],
    data: &[u8],
    c: &mut CpuState,
    mode: Mode,
    cfg: Config,
) -> (Exit, Vec<u8>) {
    let w = testkit::window();
    // SAFETY: testkit::window is mapped RW for the process lifetime; caller holds testkit::lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    c.rip = w.code;
    // SAFETY: code only accesses window data through RBX/RSI/RDI/RSP.
    let exit = unsafe { emu.run(c) };
    let mut out = vec![0u8; data.len()];
    // SAFETY: as above.
    unsafe {
        std::ptr::copy_nonoverlapping(w.data as *const u8, out.as_mut_ptr(), data.len());
    }
    (exit, out)
}

#[test]
fn vra_kernels_under_the_engine_config_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let ywb_r0 = YWB_RETRIES.load(Relaxed);

    for (kname, body) in [
        ("9-ymm", KERNEL_9_YMM),
        ("12-ymm", KERNEL_12_YMM),
        ("14-ymm", KERNEL_14_YMM),
    ] {
        let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .unwrap_or_else(|e| panic!("{kname}: {e}"));
        let code = obj.func("p");
        for seed in 1..=3u64 {
            let mut rng = Rng(0x5652_4165 ^ seed.wrapping_mul(0x9e37_79b9));
            let (init, data) = mk_state(&mut rng);
            let mut want = init.clone();
            let (we, wm) = run_window(code, &data, &mut want, Mode::Interp, Config::default());
            assert!(matches!(we, Exit::Boundary(_)), "{kname} interp: {we:?}");

            for (cname, cfg) in engine_vra_configs() {
                let mut got = init.clone();
                let (ge, gm) = run_window(code, &data, &mut got, Mode::Jit, cfg);
                assert_eq!(ge, we, "{kname} [{cname}] seed {seed}: exit mismatch");
                assert_eq!(got.rip, want.rip, "{kname} [{cname}] seed {seed}: rip");
                assert_eq!(got.gpr, want.gpr, "{kname} [{cname}] seed {seed}: gpr");
                assert_eq!(
                    got.rflags() & fl::ARITH,
                    want.rflags() & fl::ARITH,
                    "{kname} [{cname}] seed {seed}: flags"
                );
                assert_eq!(got.xmm, want.xmm, "{kname} [{cname}] seed {seed}: xmm");
                assert_eq!(got.ymmh, want.ymmh, "{kname} [{cname}] seed {seed}: ymmh");
                assert_eq!(gm, wm, "{kname} [{cname}] seed {seed}: memory");
            }
        }
    }
    assert_eq!(YWB_RETRIES.load(Relaxed), ywb_r0);
}

#[test]
fn vra_mid_body_fault_with_dirty_v18_v23_under_the_engine_config() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let ps = smc::page_size();
    let body = "\
        vpaddd %ymm15,%ymm0,%ymm0; vpaddd %ymm15,%ymm1,%ymm1; vpaddd %ymm15,%ymm2,%ymm2; \
        vpaddd %ymm15,%ymm3,%ymm3; vpaddd %ymm15,%ymm4,%ymm4; vpaddd %ymm15,%ymm5,%ymm5; \
        vpaddd %ymm15,%ymm6,%ymm6; vpaddd %ymm15,%ymm7,%ymm7; vpaddd %ymm15,%ymm8,%ymm8; \
        vpaddd %ymm15,%ymm9,%ymm9; vpaddd %ymm15,%ymm10,%ymm10; vpaddd %ymm15,%ymm11,%ymm11; \
        vpaddd %ymm15,%ymm12,%ymm12; vpaddd %ymm15,%ymm13,%ymm13; \
        vmovdqu (%rax),%ymm14; nop";
    let obj = testkit::assemble(&format!("_p:\n{}\n_e:\nnop\n", body.replace("; ", "\n")))
        .expect("assemble");
    let code = obj.func("p");

    let mut results = Vec::new();
    let ywb_r0 = YWB_RETRIES.load(Relaxed);

    let cfgs: Vec<(&str, Config)> = std::iter::once((
        "interp",
        Config {
            interp_only: true,
            ..vmmate_xtajit::x64_config()
        },
    ))
    .chain(engine_vra_configs())
    .collect();

    for (name, cfg) in &cfgs {
        // SAFETY: fresh 2-page anonymous mapping; page 1 is PROT_NONE to trigger #PF.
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
        let j = SharedJit::new(*cfg);
        j.lock().add_exit(m + code.len() as u64);
        let mut th = JitThread::new(j.clone());
        let mut rng = Rng(0x7672_6166);
        let mut cpu = CpuState::new();
        for k in 0..16 {
            cpu.xmm[k] = [rng.u64(), rng.u64()];
            cpu.ymmh[k] = [rng.u64(), rng.u64()];
        }
        cpu.rip = m;
        cpu.gpr[reg::RAX] = m + ps;
        cpu.set_rflags(0x2 | 0x1 | 0x40);
        // SAFETY: code is in page 0; page 1 faults intentionally.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}");
        results.push((
            *name,
            cpu.rip - m,
            cpu.rflags() & fl::ARITH,
            cpu.xmm,
            cpu.ymmh,
        ));
        fault::forget_cpu(&mut cpu);
        drop((th, j));
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, (2 * ps) as usize) };
    }

    let want = &results[0];
    for got in &results[1..] {
        assert_eq!(got.1, want.1, "{} vs interp: rip", got.0);
        assert_eq!(got.2, want.2, "{} vs interp: flags", got.0);
        assert_eq!(got.3, want.3, "{} vs interp: xmm", got.0);
        assert_eq!(got.4, want.4, "{} vs interp: ymmh (v18..v23 fault!)", got.0);
    }
    assert_eq!(YWB_RETRIES.load(Relaxed), ywb_r0);
}

/// MMXLOOP / LOOPSTEADY interaction with >8 values live across YMM and MMX:
/// 6 YMM uppers (`ymm0..ymm5`) are produced before entering an 8-MMX self-loop (`mm0..mm7` =
/// 14 total live vector values across the function), then read back after the loop exits.
#[test]
fn vra_mmxloop_and_steady_interaction_with_over_8_live_ymm_and_mmx() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let body = "\
        vmovdqu 0x00(%rsi),%ymm0; vmovdqu 0x20(%rsi),%ymm1; vmovdqu 0x40(%rsi),%ymm2; \
        vmovdqu 0x60(%rsi),%ymm3; vmovdqu 0x80(%rsi),%ymm4; vmovdqu 0xa0(%rsi),%ymm5; \
        vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm1,%ymm1; vpaddd %ymm3,%ymm2,%ymm2; \
        vpaddd %ymm4,%ymm3,%ymm3; vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm0,%ymm5,%ymm5; \
        movq 0xc0(%rsi),%mm0; movq 0xc8(%rsi),%mm1; movq 0xd0(%rsi),%mm2; movq 0xd8(%rsi),%mm3; \
        movq 0xe0(%rsi),%mm4; movq 0xe8(%rsi),%mm5; movq 0xf0(%rsi),%mm6; movq 0xf8(%rsi),%mm7; \
        mov $8,%ecx; \
    1:  paddw %mm1,%mm0; psubw %mm2,%mm1; paddb %mm3,%mm2; pxor %mm4,%mm3; \
        paddd %mm5,%mm4; psubd %mm6,%mm5; paddw %mm7,%mm6; pxor %mm0,%mm7; \
        sbb %r8d,%edx; add $-1,%ecx; jnz 1b; \
        movq %mm0,0x00(%rdi); movq %mm1,0x08(%rdi); movq %mm2,0x10(%rdi); movq %mm3,0x18(%rdi); \
        movq %mm4,0x20(%rdi); movq %mm5,0x28(%rdi); movq %mm6,0x30(%rdi); movq %mm7,0x38(%rdi); \
        emms; \
        vpaddd %ymm1,%ymm0,%ymm6; vpaddd %ymm3,%ymm2,%ymm7; vpaddd %ymm5,%ymm4,%ymm8; \
        vmovdqu %ymm6,0x40(%rdi); vmovdqu %ymm7,0x60(%rdi); vmovdqu %ymm8,0x80(%rdi)";
    let obj =
        testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"))).expect("assemble");
    let code = obj.func("p");

    let mut rng = Rng(0x4d4d_5856_5241);
    let (init, data) = mk_state(&mut rng);
    let mut want = init.clone();
    let (we, wm) = run_window(code, &data, &mut want, Mode::Interp, Config::default());
    assert!(matches!(we, Exit::Boundary(_)), "interp: {we:?}");
    x87::mmx_sync(&mut want);

    let ywb_r0 = YWB_RETRIES.load(Relaxed);
    let mmx_r0 = MMXR_RETRIES.load(Relaxed);

    for (cname, cfg) in engine_vra_configs() {
        let steady0 = LOOP_STEADY.load(SeqCst);
        let sheads0 = MMX_STEADY_HEADS.load(SeqCst);
        let mloops0 = MMX_LOOP_HEADS.load(SeqCst);
        let mwarm0 = MMX_WARM_HEADS.load(SeqCst);

        let mut got = init.clone();
        let (ge, gm) = run_window(code, &data, &mut got, Mode::Jit, cfg);
        assert_eq!(ge, we, "{cname}: exit mismatch");
        assert_eq!(got.rip, want.rip, "{cname}: rip");
        assert_eq!(got.gpr, want.gpr, "{cname}: gpr");
        assert_eq!(
            got.rflags() & fl::ARITH,
            want.rflags() & fl::ARITH,
            "{cname}: flags"
        );
        assert_eq!(got.xmm, want.xmm, "{cname}: xmm");
        assert_eq!(got.ymmh, want.ymmh, "{cname}: ymmh");
        x87::mmx_sync(&mut got);
        assert_eq!(got.x87.exact_m, want.x87.exact_m, "{cname}: mmx");
        assert_eq!(gm, wm, "{cname}: memory");

        if cfg.loop_steady && cfg.mmx_loop {
            assert!(
                LOOP_STEADY.load(SeqCst) > steady0 && MMX_STEADY_HEADS.load(SeqCst) > sheads0,
                "{cname}: expected LOOP_STEADY + MMX_STEADY_HEADS to fire"
            );
        } else if !cfg.loop_steady && cfg.mmx_loop {
            assert!(
                MMX_WARM_HEADS.load(SeqCst) > mwarm0 && MMX_LOOP_HEADS.load(SeqCst) > mloops0,
                "{cname}: expected MMX_WARM_HEADS + MMX_LOOP_HEADS to fire"
            );
        }
    }
    assert_eq!(YWB_RETRIES.load(Relaxed), ywb_r0);
    assert_eq!(MMXR_RETRIES.load(Relaxed), mmx_r0);
}

/// The same case under the engine's own `x64_config()`: 8-MMX + memory-operand `MMXLOOP`
/// self-loop that forces an MMX copy into `v18..v23` under `vra=true`, verifying `v18..v23`
/// residency in the loop block's emitted words, `MMX_LOOP_HEADS` / `MMX_STEADY_HEADS` engagement,
/// zero retries, and exact interpreter match.
#[test]
fn vra_mmxloop_8_mmx_mem_v18_v23_under_the_engine_config() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let body = "\
        movq 0x00(%rsi),%mm0; movq 0x08(%rsi),%mm1; movq 0x10(%rsi),%mm2; movq 0x18(%rsi),%mm3; \
        movq 0x20(%rsi),%mm4; movq 0x28(%rsi),%mm5; movq 0x30(%rsi),%mm6; movq 0x38(%rsi),%mm7; \
        mov $6,%ecx; \
    1:  paddw %mm1,%mm0; psubw %mm2,%mm1; paddb %mm3,%mm2; pxor %mm4,%mm3; \
        paddd %mm5,%mm4; psubd %mm6,%mm5; paddw %mm7,%mm6; paddw %mm0,%mm1; \
        movq 0x40(%rsi),%mm7; paddw %mm0,%mm7; \
        sbb %r8d,%edx; add $-1,%ecx; jnz 1b; \
        movq %mm0,0x00(%rdi); movq %mm1,0x08(%rdi); movq %mm2,0x10(%rdi); movq %mm3,0x18(%rdi); \
        movq %mm4,0x20(%rdi); movq %mm5,0x28(%rdi); movq %mm6,0x30(%rdi); movq %mm7,0x38(%rdi)";
    let obj =
        testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"))).expect("assemble");
    let code = obj.func("p");
    let loop_off = code
        .windows(5)
        .position(|b| b == [0xb9, 0x06, 0x00, 0x00, 0x00])
        .expect("mov $6,%ecx")
        + 5;

    let mut rng = Rng(0x4d4d_1823_ee01);
    let (init, data) = mk_state(&mut rng);
    let mut want = init.clone();
    let (we, wm) = run_window(code, &data, &mut want, Mode::Interp, Config::default());
    assert!(matches!(we, Exit::Boundary(_)), "interp: {we:?}");
    x87::mmx_sync(&mut want);

    let mmx_r0 = MMXR_RETRIES.load(Relaxed);
    let w = testkit::window();
    for (cname, cfg) in engine_vra_configs() {
        let sheads0 = MMX_STEADY_HEADS.load(SeqCst);
        let mloops0 = MMX_LOOP_HEADS.load(SeqCst);
        let mwarm0 = MMX_WARM_HEADS.load(SeqCst);

        let mut got = init.clone();
        let (ge, gm) = run_window(code, &data, &mut got, Mode::Jit, cfg);
        assert_eq!(ge, we, "{cname}: exit mismatch");
        assert_eq!(got.rip, want.rip, "{cname}: rip");
        assert_eq!(got.gpr, want.gpr, "{cname}: gpr");
        assert_eq!(
            got.rflags() & fl::ARITH,
            want.rflags() & fl::ARITH,
            "{cname}: flags"
        );
        x87::mmx_sync(&mut got);
        assert_eq!(got.x87.exact_m, want.x87.exact_m, "{cname}: mmx");
        assert_eq!(gm, wm, "{cname}: memory");

        if cfg.vra {
            if cfg.loop_steady && cfg.mmx_loop {
                assert!(
                    MMX_STEADY_HEADS.load(SeqCst) > sheads0,
                    "{cname}: expected MMX_STEADY_HEADS to fire"
                );
            } else if !cfg.loop_steady && cfg.mmx_loop {
                assert!(
                    MMX_WARM_HEADS.load(SeqCst) > mwarm0 && MMX_LOOP_HEADS.load(SeqCst) > mloops0,
                    "{cname}: expected MMX_WARM_HEADS + MMX_LOOP_HEADS to fire"
                );
            }
            // SAFETY: window is ours under testkit::lock.
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
                std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
            }
            let words = block_words(cfg, w.code + loop_off as u64).expect("loop block words");
            let low_mmx_mem = words.iter().any(|&word| {
                let pair =
                    (word & 0xffc0_03e0) == 0x6d40_0220 || (word & 0xffc0_03e0) == 0x6d00_0220;
                let single =
                    (word & 0xffc0_03e0) == 0xfd40_0380 || (word & 0xffc0_03e0) == 0xfd00_0380;
                if pair {
                    let rt = word & 31;
                    let rt2 = (word >> 10) & 31;
                    (18..=23).contains(&rt) || (18..=23).contains(&rt2)
                } else if single {
                    let rt = word & 31;
                    (18..=23).contains(&rt)
                } else {
                    false
                }
            });
            assert!(
                low_mmx_mem,
                "{cname}: expected an MMX copy in v18..v23 inside the MMXLOOP block"
            );
        }
    }
    assert_eq!(MMXR_RETRIES.load(Relaxed), mmx_r0);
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

/// Suspend at a 10-YMM self-loop head (`ycache_loop` with `v18..v31` resident) under `vra=true`:
/// every parked `ymmh` value matches the exact iteration count `laps`.
#[test]
fn vra_suspend_at_10_ymm_self_loop_head_under_the_engine_config() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // 10 YMM registers live across the self-loop back edge (exceeds 8-reg legacy pool -> uses
    // v18..v23 in ycache_loop under vra=true). Each lap adds ymm9 into ymm0..ymm8 and increments
    // the lap counter at (%r12).
    let obj = testkit::assemble(
        "_p:\n\
         1:\n\
         vpaddq %ymm9,%ymm0,%ymm0\n\
         vpaddq %ymm9,%ymm1,%ymm1\n\
         vpaddq %ymm9,%ymm2,%ymm2\n\
         vpaddq %ymm9,%ymm3,%ymm3\n\
         vpaddq %ymm9,%ymm4,%ymm4\n\
         vpaddq %ymm9,%ymm5,%ymm5\n\
         vpaddq %ymm9,%ymm6,%ymm6\n\
         vpaddq %ymm9,%ymm7,%ymm7\n\
         vpaddq %ymm9,%ymm8,%ymm8\n\
         incq (%r12)\n\
         movzbl (%r13),%eax\n\
         test %eax,%eax\n\
         jz 1b\n\
         _e:\n",
    )
    .expect("assemble");
    let code = obj.func("p");

    let cfg = Config {
        nzcv_carrier: true,
        vra: true,
        ..vmmate_xtajit::x64_config()
    };
    assert!(cfg.ycache_loop, "x64_config must have ycache_loop on");

    let ps = smc::page_size();
    // SAFETY: fresh anonymous mapping for the test code.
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

    PARKED.store(false, SeqCst);
    RESUME.store(false, SeqCst);
    PARK_CPU.store(0, SeqCst);
    SAFE_POINT.store(park as *const () as usize, SeqCst);

    let ycl0 = YCACHE_LOOP_HEADS.load(SeqCst);
    let j = SharedJit::new(cfg);
    j.lock().add_exit(base + code.len() as u64);

    let inc = [0x0001_0000_0000_0003u64, 0x0000_0005_0000_0007u64];
    let t = {
        let j = j.clone();
        std::thread::spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            for k in 0..9 {
                cpu.xmm[k] = [k as u64 + 1, (k as u64 + 1) << 16];
                cpu.ymmh[k] = [0x100 + k as u64, 0x200 + k as u64];
            }
            cpu.xmm[9] = inc;
            cpu.ymmh[9] = inc;
            cpu.rip = base;
            cpu.gpr[12] = laps;
            cpu.gpr[13] = stop;
            PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
            // SAFETY: code and boxed stop/laps live until after join.
            let e = unsafe { th.run(&mut cpu) };
            fault::forget_cpu(&mut *cpu);
            (e, cpu)
        })
    };

    wait_for("thread to start", || PARK_CPU.load(SeqCst) != 0);
    // SAFETY: boxed counter written by guest thread.
    wait_for("three laps", || unsafe {
        std::ptr::read_volatile(laps as *const u64) >= 3
    });
    let cpu = PARK_CPU.load(SeqCst) as *mut CpuState;
    // SAFETY: pending byte 0 is the suspend flag.
    unsafe { std::ptr::write_volatile(&raw mut (*cpu).pending as *mut u8, 1) };
    wait_for("thread to park", || PARKED.load(SeqCst));

    // SAFETY: guest is parked in `park` until RESUME is set.
    let parked = unsafe { &*cpu };
    // SAFETY: guest is parked.
    let n = unsafe { std::ptr::read_volatile(laps as *const u64) };
    assert_eq!(parked.rip, base, "parked away from loop head");
    for k in 0..9 {
        let want_hi = [
            (0x100 + k as u64).wrapping_add(inc[0].wrapping_mul(n)),
            (0x200 + k as u64).wrapping_add(inc[1].wrapping_mul(n)),
        ];
        assert_eq!(
            parked.ymmh[k], want_hi,
            "ymm{k} upper half mismatch at suspend after {n} laps"
        );
    }

    // SAFETY: boxed stop flag read by guest.
    unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
    RESUME.store(true, SeqCst);
    let (e, _cpu) = t.join().expect("thread");
    assert_eq!(e, Exit::Boundary(base + code.len() as u64));
    assert!(
        YCACHE_LOOP_HEADS.load(SeqCst) > ycl0,
        "expected YCACHE_LOOP_HEADS to engage on 10-YMM self-loop"
    );

    SAFE_POINT.store(0, SeqCst);
    drop(j);
    // SAFETY: thread joined; free test mapping and boxes.
    unsafe {
        libc::munmap(base as *mut _, ps as usize);
        drop(Box::from_raw(stop as *mut u8));
        drop(Box::from_raw(laps as *mut u64));
    }
}

/// i386 engine config (`vmmate_xtajit::i386_config()` + `vra: true`) mixing
/// MMX, x87 (including an `x87_f64` run), legacy SSE `cvtps2dq` and `dpps`, interleaved with >8
/// live YMM/MMX values, plus a mid-x87 page fault checking exact state (`xmm`, `ymmh`, `x87`, `eip`)
/// against the interpreter.
///
/// Note on 32-bit VEX register width: i386 has only 8 YMM registers (`ymm0..ymm7`), so the 32-bit
/// workload keeps 8 live YMM (`ymm0..ymm7`) + 6 live MMX (`mm0..mm5`) = 14 live YMM/MMX values.
/// 1. The `.code32` blocks are ALWAYS translated under exact `i386_config()` (`bits32: true,
///    vra: true`) with `STATEMAP_CHECK` on, proving `x87_f64` forms with 0 retries.
/// 2. The full `i386_config()` lever set (`x87_f64`, `x87_static`, `x87_g1`, `x87_neon`,
///    `mmx_loop`, `ywb`, `statemap`, `nzcv_carrier`, `vra`) is ALWAYS executed end-to-end (both
///    interleaved normal run and mid-x87 `fldl (%rax)` `#PF`) in 64-bit window with 10 live YMM +
///    4 live MMX = 14 live values so unentitled macOS runs still execute every code path live.
/// 3. When the process can map below 4 GiB (`!testkit::skip_i386()`), both `.code32` blocks also
///    execute live in `testkit::window32()` under `bits32: true` (including a 32-bit `PROT_NONE`
///    mid-x87 `#PF` page).
#[test]
fn vra_i386_engine_mmx_x87_sse_avx_and_mid_x87_fault() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let mut cfg32 = vmmate_xtajit::i386_config();
    assert!(
        cfg32.bits32 && cfg32.x87_f64 && cfg32.ywb && cfg32.statemap && cfg32.mmx_loop,
        "unexpected i386_config: {cfg32:?}"
    );
    cfg32.vra = true;

    // 32-bit body: 8 live YMM (ymm0..ymm7) + 6 live MMX (mm0..mm5) = 14 live YMM/MMX values,
    // interleaved with legacy SSE cvtps2dq + dpps, then emms + an x87_f64 run, then YMM readback.
    let body32 = "\
        vmovdqu 0x00(%esi),%ymm0; vmovdqu 0x20(%esi),%ymm1; vmovdqu 0x40(%esi),%ymm2; \
        vmovdqu 0x60(%esi),%ymm3; vmovdqu 0x80(%esi),%ymm4; vmovdqu 0xa0(%esi),%ymm5; \
        vmovdqu 0xc0(%esi),%ymm6; vmovdqu 0xe0(%esi),%ymm7; \
        vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm1,%ymm1; vpaddd %ymm3,%ymm2,%ymm2; \
        vpaddd %ymm4,%ymm3,%ymm3; vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm6,%ymm5,%ymm5; \
        vpaddd %ymm7,%ymm6,%ymm6; vpaddd %ymm0,%ymm7,%ymm7; \
        movq 0x100(%esi),%mm0; movq 0x108(%esi),%mm1; movq 0x110(%esi),%mm2; \
        movq 0x118(%esi),%mm3; movq 0x120(%esi),%mm4; movq 0x128(%esi),%mm5; \
        paddw %mm1,%mm0; psubw %mm2,%mm1; pxor %mm3,%mm2; paddd %mm4,%mm3; psubd %mm5,%mm4; \
        cvtps2dq %xmm1,%xmm0; dpps $0xf1,%xmm3,%xmm2; \
        paddw %mm0,%mm5; \
        movq %mm0,0x00(%edi); movq %mm1,0x08(%edi); movq %mm2,0x10(%edi); \
        movq %mm3,0x18(%edi); movq %mm4,0x20(%edi); movq %mm5,0x28(%edi); \
        emms; \
        fldl 0x140(%esi); fmull 0x148(%esi); faddl 0x150(%esi); fsubl 0x158(%esi); \
        fstpl 0x30(%edi); \
        fldl 0x160(%esi); fmull 0x168(%esi); faddl 0x170(%esi); fstpl 0x38(%edi); \
        vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm3,%ymm2,%ymm2; \
        vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm7,%ymm6,%ymm6; \
        vmovdqu %ymm0,0x40(%edi); vmovdqu %ymm2,0x60(%edi); \
        vmovdqu %ymm4,0x80(%edi); vmovdqu %ymm6,0xa0(%edi)";

    let fault32 = "\
        vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm1,%ymm1; vpaddd %ymm3,%ymm2,%ymm2; \
        vpaddd %ymm4,%ymm3,%ymm3; vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm6,%ymm5,%ymm5; \
        vpaddd %ymm7,%ymm6,%ymm6; vpaddd %ymm0,%ymm7,%ymm7; \
        cvtps2dq %xmm1,%xmm0; dpps $0xf1,%xmm3,%xmm2; \
        emms; \
        fldl 0x140(%esi); fldl 0x148(%esi); fmulp %st,%st(1); \
        fldl (%eax); \
        faddp %st,%st(1); fstpl 0x30(%edi)";

    let asm32 = |body: &str| {
        testkit::assemble(&format!(
            ".code32\n_p:\n{}\n_e:\nnop\n",
            body.replace("; ", "\n")
        ))
        .expect("assemble32")
        .func("p")
        .to_vec()
    };
    let code32 = asm32(body32);
    let fcode32 = asm32(fault32);

    // 1. Always verify exact `i386_config()` (bits32=true, vra=true) translation + STATEMAP_CHECK.
    let w64 = testkit::window();
    let sm_r0 = STATEMAP_RETRIES.load(Relaxed);
    let x87_r0 = X87_F64_RUNS.load(Relaxed);
    set_statemap_check(Some(true));
    for (label, bytes) in [("i386-body", &code32), ("i386-fault", &fcode32)] {
        // SAFETY: testkit::window is mapped RW for the process lifetime; caller holds testkit::lock.
        unsafe {
            std::ptr::write_bytes(w64.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), w64.code as *mut u8, bytes.len());
        }
        let words = block_words(cfg32, w64.code).unwrap_or_else(|| panic!("translate {label}"));
        assert!(!words.is_empty(), "{label}: empty translation");
    }
    set_statemap_check(None);
    assert!(
        X87_F64_RUNS.load(Relaxed) > x87_r0,
        "expected X87_F64_RUNS to advance under i386_config() + vra=true"
    );
    assert_eq!(
        STATEMAP_RETRIES.load(Relaxed),
        sm_r0,
        "STATEMAP_RETRIES increased on i386_config() + vra=true"
    );

    // Helper: fill finite doubles at 0x140..0x180 and clean float inputs for cvtps2dq/dpps.
    let fill_fp = |data: &mut [u8], cpu: &mut CpuState| {
        for k in 0..8usize {
            let v = 1.25 + k as f64 * 0.375;
            let o = 0x140 + k * 8;
            data[o..o + 8].copy_from_slice(&v.to_le_bytes());
        }
        for k in 0..8usize {
            let f0 = (1.5 + k as f32).to_bits() as u64;
            let f1 = (-2.25 - k as f32 * 0.5).to_bits() as u64;
            let f2 = (0.5 + k as f32 * 0.25).to_bits() as u64;
            let f3 = (3.0 - k as f32 * 0.125).to_bits() as u64;
            cpu.xmm[k] = [f0 | (f1 << 32), f2 | (f3 << 32)];
        }
        for k in 0..16usize {
            let lo = (0x1000_0001u64).wrapping_add((k as u64) << 16);
            let hi = (0x2000_0003u64).wrapping_add((k as u64) << 20);
            cpu.ymmh[k] = [lo, hi];
        }
        for k in 0..4usize {
            let o = k * 32;
            for lane in 0..8usize {
                let f = 1.0f32 + (k * 8 + lane) as f32 * 0.25;
                data[o + lane * 4..o + lane * 4 + 4].copy_from_slice(&f.to_le_bytes());
            }
        }
    };

    // 2. Always execute the full `i386_config()` lever set live in 64-bit mode (bits32=false,
    //    vra=true) with 10 live YMM + 4 live MMX = 14 live values, cvtps2dq + dpps, x87_f64 run,
    //    and mid-x87 `fldl (%rax)` #PF so macOS runs without entitlement still run every path live.
    {
        let cfg_i386_64 = Config {
            bits32: false,
            ..cfg32
        };
        let body64 = "\
            vmovdqu 0x00(%rsi),%ymm0; vmovdqu 0x20(%rsi),%ymm1; vmovdqu 0x40(%rsi),%ymm2; \
            vmovdqu 0x60(%rsi),%ymm3; vmovdqu 0x80(%rsi),%ymm4; vmovdqu 0xa0(%rsi),%ymm5; \
            vmovdqu 0xc0(%rsi),%ymm6; vmovdqu 0xe0(%rsi),%ymm7; vmovdqu 0x00(%rsi),%ymm8; \
            vmovdqu 0x20(%rsi),%ymm9; \
            vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm1,%ymm1; vpaddd %ymm3,%ymm2,%ymm2; \
            vpaddd %ymm4,%ymm3,%ymm3; vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm6,%ymm5,%ymm5; \
            vpaddd %ymm7,%ymm6,%ymm6; vpaddd %ymm8,%ymm7,%ymm7; vpaddd %ymm9,%ymm8,%ymm8; \
            vpaddd %ymm0,%ymm9,%ymm9; \
            movq 0x100(%rsi),%mm0; movq 0x108(%rsi),%mm1; movq 0x110(%rsi),%mm2; \
            movq 0x118(%rsi),%mm3; \
            paddw %mm1,%mm0; psubw %mm2,%mm1; pxor %mm3,%mm2; paddd %mm0,%mm3; \
            cvtps2dq %xmm1,%xmm0; dpps $0xf1,%xmm3,%xmm2; \
            movq %mm0,0x00(%rdi); movq %mm1,0x08(%rdi); movq %mm2,0x10(%rdi); \
            movq %mm3,0x18(%rdi); \
            emms; \
            fldl 0x140(%rsi); fmull 0x148(%rsi); faddl 0x150(%rsi); fsubl 0x158(%rsi); \
            fstpl 0x30(%rdi); \
            fldl 0x160(%rsi); fmull 0x168(%rsi); faddl 0x170(%rsi); fstpl 0x38(%rdi); \
            vpaddd %ymm9,%ymm0,%ymm0; vpaddd %ymm8,%ymm2,%ymm2; \
            vmovdqu %ymm0,0x40(%rdi); vmovdqu %ymm2,0x60(%rdi); vmovdqu %ymm9,0x80(%rdi)";
        let obj64 = testkit::assemble(&format!("_p:\n{}\n_e:\n", body64.replace("; ", "\n")))
            .expect("assemble64");
        let code64 = obj64.func("p");

        let mut rng = Rng(0x1386_5652_0001);
        let (mut init, mut data) = mk_state(&mut rng);
        init.gpr[reg::RSI] = w64.data;
        init.gpr[reg::RDI] = w64.data + 0x800;
        fill_fp(&mut data, &mut init);

        let mut want = init.clone();
        let (we, wm) = run_window(code64, &data, &mut want, Mode::Interp, Config::default());
        assert!(
            matches!(we, Exit::Boundary(_)),
            "i386-levers interp: {we:?}"
        );
        x87::mmx_sync(&mut want);

        let mut got = init.clone();
        let (ge, gm) = run_window(code64, &data, &mut got, Mode::Jit, cfg_i386_64);
        assert_eq!(ge, we, "i386-levers exit");
        assert_eq!(got.rip, want.rip, "i386-levers rip");
        assert_eq!(got.gpr, want.gpr, "i386-levers gpr");
        assert_eq!(
            got.rflags() & fl::ARITH,
            want.rflags() & fl::ARITH,
            "i386-levers flags"
        );
        assert_eq!(got.xmm, want.xmm, "i386-levers xmm");
        assert_eq!(got.ymmh, want.ymmh, "i386-levers ymmh");
        x87::mmx_sync(&mut got);
        assert_eq!(got.x87.top, want.x87.top, "i386-levers x87.top");
        assert_eq!(got.x87.tags, want.x87.tags, "i386-levers x87.tags");
        assert_eq!(
            got.x87.st.map(f64::to_bits),
            want.x87.st.map(f64::to_bits),
            "i386-levers x87.st"
        );
        assert_eq!(gm, wm, "i386-levers memory");

        // Mid-x87 page fault under the exact `i386_config()` lever set (bits32=false, vra=true).
        let fault64 = "\
            vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm1,%ymm1; vpaddd %ymm3,%ymm2,%ymm2; \
            vpaddd %ymm4,%ymm3,%ymm3; vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm6,%ymm5,%ymm5; \
            vpaddd %ymm7,%ymm6,%ymm6; vpaddd %ymm8,%ymm7,%ymm7; vpaddd %ymm9,%ymm8,%ymm8; \
            vpaddd %ymm10,%ymm9,%ymm9; \
            cvtps2dq %xmm1,%xmm0; dpps $0xf1,%xmm3,%xmm2; \
            emms; \
            fldl 0x140(%rsi); fldl 0x148(%rsi); fmulp %st,%st(1); \
            fldl (%rax); \
            faddp %st,%st(1); fstpl 0x30(%rdi)";
        let fobj64 =
            testkit::assemble(&format!("_p:\n{}\n_e:\nnop\n", fault64.replace("; ", "\n")))
                .expect("assemble fault64");
        let fcode64 = fobj64.func("p");
        let ps = smc::page_size();

        let run_fault64 = |cfg: Config| {
            // SAFETY: fresh 2-page anonymous mapping; page 1 is PROT_NONE to trigger mid-x87 #PF.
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
                std::ptr::copy_nonoverlapping(fcode64.as_ptr(), m as *mut u8, fcode64.len());
                m as u64
            };
            let j = SharedJit::new(cfg);
            j.lock().add_exit(m + fcode64.len() as u64);
            let mut th = JitThread::new(j.clone());
            let mut cpu = init.clone();
            // SAFETY: testkit::window is mapped RW for the process; caller holds testkit::lock.
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), w64.data as *mut u8, data.len());
            }
            cpu.rip = m;
            cpu.gpr[reg::RSI] = w64.data;
            cpu.gpr[reg::RDI] = w64.data + 0x800;
            cpu.gpr[reg::RAX] = m + ps;
            // SAFETY: code is in page 0; page 1 faults intentionally on `fldl (%rax)`.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(e, Exit::Fault(Fault::PageFault));
            x87::mmx_sync(&mut cpu);
            let out = (
                cpu.rip - m,
                cpu.rflags() & fl::ARITH,
                cpu.xmm,
                cpu.ymmh,
                cpu.x87.top,
                cpu.x87.tags,
                cpu.x87.st.map(f64::to_bits),
            );
            fault::forget_cpu(&mut cpu);
            drop((th, j));
            // SAFETY: our own mapping.
            unsafe { libc::munmap(m as *mut _, (2 * ps) as usize) };
            out
        };

        let want_f = run_fault64(Config {
            interp_only: true,
            ..cfg_i386_64
        });
        let got_f = run_fault64(cfg_i386_64);
        assert_eq!(got_f.0, want_f.0, "mid-x87 fault rip");
        assert_eq!(got_f.1, want_f.1, "mid-x87 fault flags");
        assert_eq!(got_f.2, want_f.2, "mid-x87 fault xmm");
        assert_eq!(got_f.3, want_f.3, "mid-x87 fault ymmh");
        assert_eq!(got_f.4, want_f.4, "mid-x87 fault x87.top");
        assert_eq!(got_f.5, want_f.5, "mid-x87 fault x87.tags");
        assert_eq!(got_f.6, want_f.6, "mid-x87 fault x87.st");
    }

    // 3. True 32-bit execution in `testkit::window32()` under `bits32: true` when entitled / Linux.
    if testkit::skip_i386() {
        return;
    }
    let w32 = testkit::window32();
    let mut data32 = vec![0u8; 0x3000];
    let mut rng = Rng(0x1386_5652_0032);
    for b in &mut data32[..0x200] {
        *b = rng.u64() as u8;
    }
    let mut init32 = CpuState::new();
    init32.bits32 = 1;
    init32.set_rflags(0x202);
    init32.mxcsr = 0x1f80;
    init32.gpr[reg::RSI] = w32.data;
    init32.gpr[reg::RDI] = w32.data + 0x800;
    init32.gpr[reg::RSP] = w32.data + 0x2800;
    fill_fp(&mut data32, &mut init32);

    let run32 = |code: &[u8], c: &mut CpuState, mode: Mode, cfg: Config| -> (Exit, Vec<u8>) {
        // SAFETY: window32 is mapped RW for the process; caller holds testkit::lock.
        unsafe {
            std::ptr::write_bytes(w32.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w32.code as *mut u8, code.len());
            std::ptr::copy_nonoverlapping(data32.as_ptr(), w32.data as *mut u8, data32.len());
        }
        let mut emu = Emulator::with_config(mode, cfg);
        emu.add_exit(w32.code + code.len() as u64);
        c.rip = w32.code;
        c.bits32 = 1;
        // SAFETY: code and data live in window32 (plus optional guard32 for fault test).
        let exit = unsafe { emu.run(c) };
        let mut out = vec![0u8; data32.len()];
        // SAFETY: window32 data is mapped RW for the process.
        unsafe {
            std::ptr::copy_nonoverlapping(w32.data as *const u8, out.as_mut_ptr(), data32.len());
        }
        (exit, out)
    };

    let mut want32 = init32.clone();
    let (we32, wm32) = run32(
        &code32,
        &mut want32,
        Mode::Interp,
        Config {
            bits32: true,
            ..Config::default()
        },
    );
    assert!(matches!(we32, Exit::Boundary(_)), "i386 interp: {we32:?}");
    x87::mmx_sync(&mut want32);

    let mut got32 = init32.clone();
    let (ge32, gm32) = run32(&code32, &mut got32, Mode::Jit, cfg32);
    x87::mmx_sync(&mut got32);
    assert_eq!(ge32, we32, "i386 exit");
    assert_eq!(got32.rip, want32.rip, "i386 eip");
    assert_eq!(got32.gpr[..8], want32.gpr[..8], "i386 gpr");
    assert_eq!(
        got32.rflags() & fl::ARITH,
        want32.rflags() & fl::ARITH,
        "i386 flags"
    );
    assert_eq!(got32.xmm[..8], want32.xmm[..8], "i386 xmm");
    assert_eq!(got32.ymmh[..8], want32.ymmh[..8], "i386 ymmh");
    assert_eq!(got32.x87.top, want32.x87.top, "i386 x87.top");
    assert_eq!(got32.x87.tags, want32.x87.tags, "i386 x87.tags");
    assert_eq!(
        got32.x87.st.map(f64::to_bits),
        want32.x87.st.map(f64::to_bits),
        "i386 x87.st"
    );
    assert_eq!(gm32, wm32, "i386 memory");

    // Mid-x87 #PF under true 32-bit `bits32: true` with a 32-bit PROT_NONE guard page.
    let ps = smc::page_size() as usize;
    let guard32 = testkit::map_fixed(0x2100_0000, ps).expect("map 32-bit guard page");
    // SAFETY: fresh mapping we just created at 0x2100_0000.
    unsafe {
        assert_eq!(libc::mprotect(guard32 as *mut _, ps, libc::PROT_NONE), 0);
    }
    let run_fault32 = |cfg: Config| {
        let mut cpu = init32.clone();
        cpu.gpr[reg::RAX] = guard32;
        let (e, _) = run32(&fcode32, &mut cpu, Mode::Jit, cfg);
        assert_eq!(e, Exit::Fault(Fault::PageFault));
        x87::mmx_sync(&mut cpu);
        (
            cpu.rip - w32.code,
            cpu.rflags() & fl::ARITH,
            cpu.xmm[..8].to_vec(),
            cpu.ymmh[..8].to_vec(),
            cpu.x87.top,
            cpu.x87.tags,
            cpu.x87.st.map(f64::to_bits),
        )
    };
    let want_f32 = run_fault32(Config {
        interp_only: true,
        ..cfg32
    });
    let got_f32 = run_fault32(cfg32);
    // SAFETY: unmap the guard page we created above.
    unsafe { libc::munmap(guard32 as *mut _, ps) };
    assert_eq!(got_f32.0, want_f32.0, "i386 mid-x87 fault eip");
    assert_eq!(got_f32.1, want_f32.1, "i386 mid-x87 fault flags");
    assert_eq!(got_f32.2, want_f32.2, "i386 mid-x87 fault xmm[0..8]");
    assert_eq!(got_f32.3, want_f32.3, "i386 mid-x87 fault ymmh[0..8]");
    assert_eq!(got_f32.4, want_f32.4, "i386 mid-x87 fault x87.top");
    assert_eq!(got_f32.5, want_f32.5, "i386 mid-x87 fault x87.tags");
    assert_eq!(got_f32.6, want_f32.6, "i386 mid-x87 fault x87.st");
}
