//! OPT-X64 S1 Slice 3 tests (plan-v2 §3.1, §3.3 caps, §4.1 item 3):
//! 1. Per-form retry proof: every raising VEX/MMX form in `tests/common/mutation_forms.rs::FORMS`
//!    plus explicit `Vperm(4)` reg/mem, `Vpermil(8)` reg/mem, `ShrE`, `Addsub`, `Blendv`, `Fma`
//!    with/without `exact_de`, `fp_packed(Mem)`, and `Maddubs(Mem)` run with 8 dirty uppers
//!    (capped to 3 on `low_blocked` forms), asserting `YWB_RETRIES` and `MMXR_RETRIES` do not
//!    increase and matching the interpreter bit for bit.
//! 2. 9-, 12-, and 14-live-YMM kernels across `{default+vra, ywb+vra, every+vra, region+vra,
//!    unit+vra, exact_de+vra}` and `set_statemap_check(Some(true))`, compared against `Mode::Interp`.
//! 3. Mid-body page fault and `#GP` alignment fault with dirty YMM uppers resident in `v18..v23`,
//!    verifying `STATEMAP_APPLIED` increments and all 16 `ymmh` registers match `Mode::Interp`.

#[path = "common/mutation_forms.rs"]
mod mutation_forms;

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{
    AVXQ_ALL, Config, DEFER_RETRIES, MADDKEEP_HITS, MMX_LOOP_HEADS, MMX_STEADY_HEADS,
    MMX_WARM_HEADS, MMXR_RETRIES, MMXWB_STORES, STATEMAP_APPLIED, STATEMAP_CHECKED,
    STATEMAP_RETRIES, VRA_INPLACE, VRA_LOW_EVICTS, VRA_SPILLS, YWB_KEPT, YWB_RETRIES, block_words,
    fault, last_exhaust_slot0, pool_exhaust_fallbacks, set_force_pool_exhaust_at,
    set_statemap_check,
};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode, x87};

const S32: &[u32] = &[
    0x7fc0_0000,
    0xffc0_0000,
    0x7fe1_2345,
    0xff91_0001,
    0x7f80_0000,
    0xff80_0000,
    0x0000_0000,
    0x8000_0000,
    0x0000_0001,
    0x3f80_0000,
    0xbf80_0000,
    0x4040_0000,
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
    // Keep valid masked MXCSR words at the standard mutation_forms offsets (0x390/0x394/0x398)
    // relative to RDI so forms containing `ldmxcsr 0x390(%rdi)` never #GP on reserved bits.
    let rdi_off = (c.gpr[reg::RDI] - testkit::window().data) as usize;
    for (slot, mxcsr) in [(0x390usize, 0x1f80u32), (0x394, 0x3f80), (0x398, 0x1f80)] {
        if rdi_off + slot + 4 <= data.len() {
            data[rdi_off + slot..rdi_off + slot + 4].copy_from_slice(&mxcsr.to_le_bytes());
        }
    }
    for k in 0..16 {
        c.xmm[k] = [special(rng, nan_rate), special(rng, nan_rate)];
        c.ymmh[k] = [special(rng, nan_rate), special(rng, nan_rate)];
    }
    for k in 0..8u8 {
        x87::mmx_set(&mut c, k, rng.u64());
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
    // SAFETY: code only accesses window data through RBX/RSI/RDI/RSP.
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
    flag_mask: u64,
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
        jc.mxcsr = (jc.mxcsr & !0x02) | (ic.mxcsr & 0x02);
    }
    assert_eq!(jc.rip, ic.rip, "{label}: rip mismatch");
    assert_eq!(jc.gpr, ic.gpr, "{label}: gpr mismatch");
    assert_eq!(
        jc.flags.rflags() & flag_mask,
        ic.flags.rflags() & flag_mask,
        "{label}: flags mismatch"
    );
    assert_eq!(
        jc.mxcsr, ic.mxcsr,
        "{label}: mxcsr mismatch ({:#x} vs {:#x})",
        jc.mxcsr, ic.mxcsr
    );
    assert_eq!(jc.xmm, ic.xmm, "{label}: xmm mismatch");
    assert_eq!(jc.ymmh, ic.ymmh, "{label}: ymmh mismatch");
    x87::mmx_sync(&mut ic);
    x87::mmx_sync(&mut jc);
    assert_eq!(jc.x87.exact_m, ic.x87.exact_m, "{label}: mmx mismatch");
    assert_eq!(jd, id, "{label}: memory mismatch");
}

fn vra_ywb_cfg() -> Config {
    Config {
        vra: true,
        ywb: true,
        statemap: true,
        avxq: AVXQ_ALL,
        maddubs_keep: true,
        shuf_single: true,
        mmxv: true,
        mmxwb: true,
        mmxr: true,
        ..Config::default().with_levers("every").expect("every")
    }
}

/// 8 distinct dirty YMM uppers (`ymm8..ymm15`) that only read `ymm0..ymm7` and touch no GPRs/flags.
const DIRTY8_VEX: &str = "vpaddd %ymm1,%ymm0,%ymm8; vpaddd %ymm2,%ymm0,%ymm9; \
                          vpaddd %ymm3,%ymm0,%ymm10; vpaddd %ymm4,%ymm0,%ymm11; \
                          vpaddd %ymm5,%ymm0,%ymm12; vpaddd %ymm6,%ymm0,%ymm13; \
                          vpaddd %ymm7,%ymm0,%ymm14; vpaddd %ymm8,%ymm9,%ymm15";

/// 9 distinct dirty YMM uppers (`ymm7..ymm15`) for `YWB_PROTECT_MAX_VRA = 9`.
const DIRTY9_VEX: &str = "vpaddd %ymm1,%ymm0,%ymm7; vpaddd %ymm1,%ymm0,%ymm8; \
                          vpaddd %ymm2,%ymm0,%ymm9; vpaddd %ymm3,%ymm0,%ymm10; \
                          vpaddd %ymm4,%ymm0,%ymm11; vpaddd %ymm5,%ymm0,%ymm12; \
                          vpaddd %ymm6,%ymm0,%ymm13; vpaddd %ymm7,%ymm0,%ymm14; \
                          vpaddd %ymm8,%ymm9,%ymm15";

/// 9 distinct dirty YMM uppers (`ymm0..ymm8`) touching NO other YMM registers, leaving
/// `ymm9..ymm15` completely cold (uncached in the pool) for cold-operand cap-9 testing.
const DIRTY9_COLD_VEX: &str = "vpaddd %ymm0,%ymm0,%ymm0; vpaddd %ymm0,%ymm1,%ymm1; \
                               vpaddd %ymm0,%ymm2,%ymm2; vpaddd %ymm0,%ymm3,%ymm3; \
                               vpaddd %ymm0,%ymm4,%ymm4; vpaddd %ymm0,%ymm5,%ymm5; \
                               vpaddd %ymm0,%ymm6,%ymm6; vpaddd %ymm0,%ymm7,%ymm7; \
                               vpaddd %ymm0,%ymm8,%ymm8";

/// 3 distinct dirty YMM uppers (`ymm0..ymm2`) leaving `ymm3..ymm15` cold (for `low_blocked` /
/// `exact_de` cap-3 testing).
const DIRTY3_COLD_VEX: &str = "vpaddd %ymm0,%ymm0,%ymm0; vpaddd %ymm0,%ymm1,%ymm1; \
                               vpaddd %ymm0,%ymm2,%ymm2";

/// 8 distinct dirty MMX values (`mm0..mm7`) inside an MMX run.
const DIRTY8_MMX: &str = "paddw %mm1,%mm0; psubw %mm2,%mm1; paddb %mm3,%mm2; pxor %mm4,%mm3; \
                          paddd %mm5,%mm4; psubd %mm6,%mm5; paddw %mm7,%mm6; pxor %mm0,%mm7";

fn is_vex_inst(inst: &str) -> bool {
    let m = inst.split_whitespace().next().unwrap_or("");
    m.starts_with('v') && m.len() >= 3
}

fn is_mmx_inst(inst: &str) -> bool {
    inst.contains("%mm")
}

/// Extra raising VEX forms required by plan-v2 §4.1 item 3 beyond `mutation_forms::FORMS`.
const EXTRA_VEX_FORMS: &[(&str, &str)] = &[
    ("Vperm(4) vpermd reg", "vpermd %ymm1,%ymm2,%ymm3"),
    ("Vperm(4) vpermps reg", "vpermps %ymm1,%ymm2,%ymm3"),
    ("Vperm(4) vpermd mem", "vpermd 0x40(%rbx),%ymm2,%ymm3"),
    ("Vperm(4) vpermps mem", "vpermps 0x40(%rbx),%ymm2,%ymm3"),
    ("Vpermil(8) vpermilpd reg", "vpermilpd %ymm1,%ymm2,%ymm3"),
    (
        "Vpermil(8) vpermilpd mem",
        "vpermilpd 0x40(%rbx),%ymm2,%ymm3",
    ),
    ("Vpermil(8) vpermilps reg", "vpermilps %ymm1,%ymm2,%ymm3"),
    (
        "Vpermil(8) vpermilps mem",
        "vpermilps 0x40(%rbx),%ymm2,%ymm3",
    ),
    ("ShrE vpsrlvd reg", "vpsrlvd %ymm1,%ymm2,%ymm3"),
    ("ShrE vpsrlvd mem", "vpsrlvd 0x40(%rbx),%ymm2,%ymm3"),
    ("ShrE vpsrlvq reg", "vpsrlvq %ymm1,%ymm2,%ymm3"),
    ("ShrE vpsrlvq mem", "vpsrlvq 0x40(%rbx),%ymm2,%ymm3"),
    ("ShlE vpsllvd mem", "vpsllvd 0x40(%rbx),%ymm2,%ymm3"),
    ("SarE vpsravd mem", "vpsravd 0x40(%rbx),%ymm2,%ymm3"),
    ("Addsub vaddsubps reg", "vaddsubps %ymm1,%ymm2,%ymm3"),
    ("Addsub vaddsubps mem", "vaddsubps 0x40(%rbx),%ymm2,%ymm3"),
    ("Addsub vaddsubpd mem", "vaddsubpd 0x40(%rbx),%ymm2,%ymm3"),
    ("Blendv vblendvps reg", "vblendvps %ymm4,%ymm1,%ymm2,%ymm3"),
    (
        "Blendv vblendvps mem",
        "vblendvps %ymm4,0x40(%rbx),%ymm2,%ymm3",
    ),
    (
        "Blendv vblendvpd mem",
        "vblendvpd %ymm4,0x40(%rbx),%ymm2,%ymm3",
    ),
    (
        "Blendv vpblendvb mem",
        "vpblendvb %ymm4,0x40(%rbx),%ymm2,%ymm3",
    ),
    ("Fma vfmadd231ps reg", "vfmadd231ps %ymm1,%ymm2,%ymm3"),
    ("Fma vfmadd231ps mem", "vfmadd231ps 0x40(%rbx),%ymm2,%ymm3"),
    ("Fma vfmadd132pd mem", "vfmadd132pd 0x40(%rbx),%ymm2,%ymm3"),
    ("Fma vfmadd213ps mem", "vfmadd213ps 0x40(%rbx),%ymm2,%ymm3"),
    ("fp_packed vaddps mem", "vaddps 0x40(%rbx),%ymm2,%ymm3"),
    ("fp_packed vsubpd mem", "vsubpd 0x40(%rbx),%ymm2,%ymm3"),
    ("fp_packed vmulps mem", "vmulps 0x40(%rbx),%ymm2,%ymm3"),
    ("fp_packed vdivpd mem", "vdivpd 0x40(%rbx),%ymm2,%ymm3"),
    ("Maddubs mem", "vpmaddubsw 0x40(%rbx),%ymm2,%ymm3"),
    ("Maddubs reg", "vpmaddubsw %ymm1,%ymm2,%ymm3"),
    (
        "Maddubs pair reg",
        "vpmaddubsw %ymm1,%ymm2,%ymm3; vpmaddubsw %ymm1,%ymm4,%ymm5",
    ),
    ("Vzero", "vzeroupper"),
    ("L3 Pack mem", "vpackssdw 0x40(%rbx),%ymm2,%ymm3"),
    ("L3 Pshufb mem", "vpshufb 0x40(%rbx),%ymm2,%ymm3"),
    ("L3 Phadd mem", "vphaddsw 0x40(%rbx),%ymm2,%ymm3"),
    (
        "Low-blocked vdpps mem",
        "vdpps $0xf1,0x40(%rbx),%ymm2,%ymm3",
    ),
    ("Low-blocked vptest mem", "vptest 0x40(%rbx),%ymm2"),
    (
        "Low-blocked vshufps mem",
        "vshufps $0x1b,0x40(%rbx),%ymm2,%ymm3",
    ),
    // Widened lane & exact_de forms.
    ("Lane vpshufd mem", "vpshufd $0x1b,0x40(%rbx),%ymm3"),
    ("Lane vpunpcklbw mem", "vpunpcklbw 0x40(%rbx),%ymm2,%ymm3"),
    ("Lane vpunpckhwd mem", "vpunpckhwd 0x40(%rbx),%ymm2,%ymm3"),
    ("Lane vcmpltps mem", "vcmpltps 0x40(%rbx),%ymm2,%ymm3"),
    ("Lane vcmpeqpd mem", "vcmpeqpd 0x40(%rbx),%ymm2,%ymm3"),
    ("Lane vpblendw mem", "vpblendw $0xaa,0x40(%rbx),%ymm2,%ymm3"),
    ("Lane vblendps mem", "vblendps $0x55,0x40(%rbx),%ymm2,%ymm3"),
    ("Lane vpinsrw mem", "vpinsrw $3,0x40(%rbx),%xmm2,%xmm3"),
    ("Lane vpinsrd mem", "vpinsrd $1,0x40(%rbx),%xmm2,%xmm3"),
    (
        "Lane vinsertps mem",
        "vinsertps $0x10,0x40(%rbx),%xmm2,%xmm3",
    ),
    ("Lane vphminposuw mem", "vphminposuw 0x40(%rbx),%xmm3"),
    ("Hadd vhaddps mem", "vhaddps 0x40(%rbx),%ymm2,%ymm3"),
    ("Hadd vhaddpd mem", "vhaddpd 0x40(%rbx),%ymm2,%ymm3"),
    ("Cvtps2pd mem", "vcvtps2pd 0x40(%rbx),%ymm3"),
    ("Cvtpd2ps mem", "vcvtpd2psy 0x40(%rbx),%xmm3"),
    ("Cvtps2ph mem", "vcvtps2ph $0,%ymm2,0x80(%rdi)"),
];

/// Cold-operand raising VEX forms (Claude M1): sources are `ymm10..ymm15`, completely untouched by
/// `DIRTY9_COLD_VEX` (`ymm0..ymm8` dirty). Every form here is non-`low_blocked` under default
/// `exact_de = false`, so 9 dirty uppers must stay protected with 0 `VRA_SPILLS` and 0 retries.
const COLD_VEX_FORMS: &[(&str, &str)] = &[
    ("cold Vperm(4) vpermd reg", "vpermd %ymm11,%ymm12,%ymm13"),
    (
        "cold Vperm(4) vpermd mem",
        "vpermd 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Vperm(4) vpermps mem",
        "vpermps 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Vpermil(8) vpermilpd reg",
        "vpermilpd %ymm11,%ymm12,%ymm13",
    ),
    (
        "cold Vpermil(8) vpermilpd mem",
        "vpermilpd 0x40(%rbx),%ymm12,%ymm13",
    ),
    ("cold ShrE vpsrlvd mem", "vpsrlvd 0x40(%rbx),%ymm12,%ymm13"),
    ("cold ShrE vpsrlvq mem", "vpsrlvq 0x40(%rbx),%ymm12,%ymm13"),
    ("cold ShlE vpsllvd mem", "vpsllvd 0x40(%rbx),%ymm12,%ymm13"),
    ("cold SarE vpsravd mem", "vpsravd 0x40(%rbx),%ymm12,%ymm13"),
    (
        "cold Addsub vaddsubps mem",
        "vaddsubps 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Addsub vaddsubpd mem",
        "vaddsubpd 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Blendv vblendvps mem",
        "vblendvps %ymm14,0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Blendv vpblendvb mem",
        "vpblendvb %ymm14,0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Fma vfmadd231ps mem",
        "vfmadd231ps 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Fma vfmadd132pd mem",
        "vfmadd132pd 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold fp_packed vaddps mem",
        "vaddps 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold fp_packed vdivpd mem",
        "vdivpd 0x40(%rbx),%ymm12,%ymm13",
    ),
    ("cold Maddubs mem", "vpmaddubsw 0x40(%rbx),%ymm12,%ymm13"),
    ("cold L3 Pack mem", "vpackssdw 0x40(%rbx),%ymm12,%ymm13"),
    ("cold L3 Pshufb mem", "vpshufb 0x40(%rbx),%ymm12,%ymm13"),
    ("cold L3 Phadd mem", "vphaddsw 0x40(%rbx),%ymm12,%ymm13"),
    ("cold Lane vpshufd mem", "vpshufd $0x1b,0x40(%rbx),%ymm13"),
    (
        "cold Lane vpunpcklbw mem",
        "vpunpcklbw 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Lane vpunpckhwd mem",
        "vpunpckhwd 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Lane vcmpltps mem",
        "vcmpltps 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Lane vcmpeqpd mem",
        "vcmpeqpd 0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Lane vpblendw mem",
        "vpblendw $0xaa,0x40(%rbx),%ymm12,%ymm13",
    ),
    (
        "cold Lane vblendps mem",
        "vblendps $0x55,0x40(%rbx),%ymm12,%ymm13",
    ),
    ("cold Hadd vhaddps mem", "vhaddps 0x40(%rbx),%ymm12,%ymm13"),
    ("cold Hadd vhaddpd mem", "vhaddpd 0x40(%rbx),%ymm12,%ymm13"),
    ("cold Cvtps2pd mem", "vcvtps2pd 0x40(%rbx),%ymm13"),
    ("cold Cvtpd2ps mem", "vcvtpd2psy 0x40(%rbx),%xmm13"),
    ("cold Cvtps2ph mem", "vcvtps2ph $0,%ymm12,0x80(%rdi)"),
];

const EXTRA_MMX_FORMS: &[(&str, &str)] = &[
    ("mmx paddw mem", "paddw 0x60(%rbx),%mm0"),
    ("mmx psubd mem", "psubd 0x60(%rbx),%mm1"),
    ("mmx pmaddubsw mem", "pmaddubsw 0x60(%rbx),%mm2"),
    ("mmx phaddsw mem", "phaddsw 0x60(%rbx),%mm3"),
    ("mmx phsubw mem", "phsubw 0x60(%rbx),%mm4"),
    ("mmx pshufb mem", "pshufb 0x60(%rbx),%mm5"),
    ("mmx psignw mem", "psignw 0x60(%rbx),%mm6"),
    ("mmx pavgb mem", "pavgb 0x60(%rbx),%mm7"),
    ("mmx movq store", "movq %mm0,0x80(%rdi)"),
];

/// Plan §4.1 item 3 + Slice 4 cap 9: per-form retry proof with 8 and 9 dirty uppers (3 under
/// `low_blocked`), plus 2-accumulator `nan_acc2` deferred run at cap 9.
#[test]
fn per_form_retry_proof_8_and_9_dirty_uppers_zero_retries() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let cfg_norm = vra_ywb_cfg();
    let cfg_de = Config {
        exact_de: true,
        ..cfg_norm
    };
    let cfg_acc2 = Config {
        nan_acc2: true,
        ..cfg_norm
    };

    let ywb_r0 = YWB_RETRIES.load(Ordering::Relaxed);
    let mmx_r0 = MMXR_RETRIES.load(Ordering::Relaxed);
    let kept0 = YWB_KEPT.load(Ordering::Relaxed);

    // 1. Every VEX and MMX form in mutation_forms::FORMS (VEX at both 8 and 9 dirty uppers).
    let mut vex_count = 0usize;
    let mut mmx_count = 0usize;
    for (idx, &(src, flag_mask, checked, _)) in mutation_forms::FORMS.iter().enumerate() {
        let parts: Vec<&str> = src
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let has_vex = parts.iter().any(|p| is_vex_inst(p));
        let has_mmx = parts.iter().any(|p| is_mmx_inst(p));
        if !has_vex && !has_mmx {
            continue;
        }
        let pos = (checked as usize).min(parts.len());
        let preambles: &[(&str, &str)] = if has_vex {
            vex_count += 1;
            &[("dirty8", DIRTY8_VEX), ("dirty9", DIRTY9_VEX)]
        } else {
            mmx_count += 1;
            &[("mmx8", DIRTY8_MMX)]
        };
        for &(tag, pre) in preambles {
            let mut rebuilt = Vec::with_capacity(parts.len() + 1);
            rebuilt.extend_from_slice(&parts[..pos]);
            rebuilt.push(pre);
            rebuilt.extend_from_slice(&parts[pos..]);
            let body = rebuilt.join("; ");
            let obj = assemble(&body);

            let mut rng = Rng(0x5652_4133 ^ (idx as u64).wrapping_mul(0x9e37_79b9));
            let (init, data) = mk_state(&mut rng, 4);
            let yr_before = YWB_RETRIES.load(Ordering::Relaxed);
            let mr_before = MMXR_RETRIES.load(Ordering::Relaxed);
            let kept_before = YWB_KEPT.load(Ordering::Relaxed);
            assert_eq_interp(
                &format!("FORMS[{idx}] [{tag}] `{src}`"),
                &obj,
                &init,
                &data,
                cfg_norm,
                flag_mask,
                false,
            );
            assert_eq!(
                YWB_RETRIES.load(Ordering::Relaxed),
                yr_before,
                "YWB_RETRIES increased on FORMS[{idx}] [{tag}] `{src}`"
            );
            assert_eq!(
                MMXR_RETRIES.load(Ordering::Relaxed),
                mr_before,
                "MMXR_RETRIES increased on FORMS[{idx}] [{tag}] `{src}`"
            );
            // Every raising VEX checked instruction (memory operand on a VEX form) must keep
            // dirty uppers across the instruction rather than having flushed them earlier.
            if has_vex
                && parts
                    .get(pos)
                    .is_some_and(|p| is_vex_inst(p) && p.contains("(%"))
            {
                assert!(
                    YWB_KEPT.load(Ordering::Relaxed) > kept_before,
                    "YWB_KEPT did not advance on raising FORMS[{idx}] [{tag}] `{src}`"
                );
            }
        }
    }
    assert!(
        vex_count >= 25,
        "expected VEX forms in FORMS, got {vex_count}"
    );
    assert!(
        mmx_count >= 2,
        "expected MMX forms in FORMS, got {mmx_count}"
    );

    // 2. Explicit extra raising VEX forms at 8 and 9 dirty uppers (plus exact_de for all
    //    `de_check` VEX ops: Fma, fp_packed, Addsub, Hadd, Cvtps2pd, Cvtpd2ps, Cvtps2ph).
    for (idx, &(name, form)) in EXTRA_VEX_FORMS.iter().enumerate() {
        let test_de = name.starts_with("Fma")
            || name.starts_with("fp_packed")
            || name.starts_with("Addsub")
            || name.starts_with("Hadd")
            || name.starts_with("Cvtps2pd")
            || name.starts_with("Cvtpd2ps")
            || name.starts_with("Cvtps2ph");
        // Forms that enter `low_blocked` under default `exact_de = false` (legacy `lanes()` /
        // `sse()` / `dp()` / `ptest()`, or `vzeroupper` which drops dirty) are expected to evict
        // or drop dirty uppers down to cap 3 rather than keep all 9 protected.
        let low_blocked_default = name.starts_with("Low-blocked")
            || name.starts_with("Vpermil(8) vpermilps")
            || name.contains("vpshufd")
            || name.contains("vpunpck")
            || name.contains("vcmplt")
            || name.contains("vcmpeq")
            || name.contains("vpinsr")
            || name.contains("vinsertps")
            || name.contains("vphminposuw");
        let is_raising = form.contains("(%")
            || name.starts_with("Fma")
            || name.starts_with("fp_packed")
            || name.starts_with("Addsub")
            || name.starts_with("Hadd")
            || name.starts_with("Cvt")
            || name.contains("vcmplt")
            || name.contains("vcmpeq");
        let cfgs: &[(&str, Config)] = if test_de {
            &[("vra", cfg_norm), ("vra+exact_de", cfg_de)]
        } else {
            &[("vra", cfg_norm)]
        };
        for &(tag, pre) in &[("dirty8", DIRTY8_VEX), ("dirty9", DIRTY9_VEX)] {
            // No trailing raising store: `assert_eq_interp` checks all 16 xmm/ymmh at block exit,
            // so any `VRA_SPILLS` delta comes solely from the preamble or the tested form itself.
            let body = format!("{pre}; {form}");
            let obj = assemble(&body);
            for &(cname, cfg) in cfgs {
                let mut rng =
                    Rng(0x5652_41ee ^ (idx as u64).wrapping_mul(0x517c_c1b7) ^ pre.len() as u64);
                let (init, data) = mk_state(&mut rng, 4);
                let yr_before = YWB_RETRIES.load(Ordering::Relaxed);
                let kept_before = YWB_KEPT.load(Ordering::Relaxed);
                let spills_before = VRA_SPILLS.load(Ordering::Relaxed);
                let mk_before = MADDKEEP_HITS.load(Ordering::Relaxed);
                assert_eq_interp(
                    &format!("{name} [{tag}/{cname}]"),
                    &obj,
                    &init,
                    &data,
                    cfg,
                    fl::ARITH,
                    cfg.exact_de,
                );
                assert_eq!(
                    YWB_RETRIES.load(Ordering::Relaxed),
                    yr_before,
                    "YWB_RETRIES increased on {name} [{tag}/{cname}]"
                );
                if is_raising && name != "Vzero" {
                    assert!(
                        YWB_KEPT.load(Ordering::Relaxed) > kept_before,
                        "YWB_KEPT did not advance on raising form {name} [{tag}/{cname}]"
                    );
                }
                if tag == "dirty9" && !cfg.exact_de && !low_blocked_default && name != "Vzero" {
                    if name == "Maddubs pair reg" {
                        // Non-raising register pair (`yc.protect == 0`, `vra` config only) enters
                        // `MbKeep` when `unbusy >= 8 && clean >= 3`: 9 dirty + 2 inputs + 5 kept +
                        // 1 dest = 17 > 14 pool regs, so exactly 3 unprotected dirty slots spill
                        // via `yalloc` while the second instruction reuses the kept multiplier.
                        assert_eq!(
                            VRA_SPILLS.load(Ordering::Relaxed),
                            spills_before + 3,
                            "VRA_SPILLS mismatch on dirty9 {name} [{tag}/{cname}]"
                        );
                        assert!(
                            MADDKEEP_HITS.load(Ordering::Relaxed) > mk_before,
                            "MADDKEEP_HITS did not advance on dirty9 {name} [{tag}/{cname}]"
                        );
                    } else {
                        assert_eq!(
                            VRA_SPILLS.load(Ordering::Relaxed),
                            spills_before,
                            "VRA_SPILLS increased on non-low_blocked dirty9 form {name} [{tag}/{cname}]"
                        );
                    }
                }
            }
        }
    }

    // 2a. Cold-operand cap-9 proof (Claude M1): `DIRTY9_COLD_VEX` dirties `ymm0..ymm8` only,
    //     leaving `ymm10..ymm15` completely uncached so every tested form must allocate pool slots
    //     for its cold source uppers + memory upper + output + scratch while 9 dirty uppers stay
    //     protected with 0 retries and (outside low_blocked) 0 VRA_SPILLS.
    for (idx, &(name, form)) in COLD_VEX_FORMS.iter().enumerate() {
        let low_blocked_default = name.contains("vpshufd")
            || name.contains("vpunpck")
            || name.contains("vcmplt")
            || name.contains("vcmpeq");
        let is_raising = form.contains("(%")
            || name.contains("Fma")
            || name.contains("fp_packed")
            || name.contains("Addsub")
            || name.contains("Hadd")
            || name.contains("Cvt")
            || name.contains("vcmplt")
            || name.contains("vcmpeq");
        let body = format!("{DIRTY9_COLD_VEX}; {form}");
        let obj = assemble(&body);
        let mut rng = Rng(0x5652_c01d ^ (idx as u64).wrapping_mul(0x9e37_79b9));
        let (init, data) = mk_state(&mut rng, 4);
        let yr_before = YWB_RETRIES.load(Ordering::Relaxed);
        let kept_before = YWB_KEPT.load(Ordering::Relaxed);
        let spills_before = VRA_SPILLS.load(Ordering::Relaxed);
        assert_eq_interp(
            &format!("{name} [dirty9-cold]"),
            &obj,
            &init,
            &data,
            cfg_norm,
            fl::ARITH,
            false,
        );
        assert_eq!(
            YWB_RETRIES.load(Ordering::Relaxed),
            yr_before,
            "YWB_RETRIES increased on {name} [dirty9-cold]"
        );
        if is_raising {
            assert!(
                YWB_KEPT.load(Ordering::Relaxed) > kept_before,
                "YWB_KEPT did not advance on {name} [dirty9-cold]"
            );
        }
        if !low_blocked_default {
            assert_eq!(
                VRA_SPILLS.load(Ordering::Relaxed),
                spills_before,
                "VRA_SPILLS increased on non-low_blocked cold form {name} [dirty9-cold]"
            );
        }
    }

    // 2b. Entering a 2-accumulator deferred NaN run (`nan_acc2`, ACC + ACC2 reserved = 2 regs)
    //     from 9 dirty uppers. Note: `run_begin` flushes dirty uppers and `defer.is_some()` sets
    //     `ydefer = false` inside the run (0 dirty uppers during the run itself); this checks the
    //     handoff from 9 dirty uppers into `nan_acc2` and raising mem `fp_packed` ops under
    //     `ACC`+`ACC2` reservation.
    let defer_ps9 = "\
        vaddps %ymm0,%ymm1,%ymm7; vaddps %ymm0,%ymm1,%ymm8; vaddps %ymm0,%ymm1,%ymm9; \
        vaddps %ymm0,%ymm1,%ymm10; vaddps %ymm0,%ymm1,%ymm11; vaddps %ymm0,%ymm1,%ymm12; \
        vaddps %ymm0,%ymm1,%ymm13; vaddps %ymm0,%ymm1,%ymm14; vaddps %ymm0,%ymm1,%ymm15; \
        vaddps 0x40(%rbx),%ymm2,%ymm3; vmulps 0x60(%rbx),%ymm3,%ymm4; vmovdqu %ymm4,0x80(%rdi)";
    {
        let obj = assemble(defer_ps9);
        let mut rng = Rng(0xdef9_acc2);
        let (init, data) = mk_state(&mut rng, 4);
        let yr_before = YWB_RETRIES.load(Ordering::Relaxed);
        let dr_before = DEFER_RETRIES.load(Ordering::Relaxed);
        assert_eq_interp(
            "defer+nan_acc2 handoff from 9-dirty to fp_packed(Mem)",
            &obj,
            &init,
            &data,
            cfg_acc2,
            fl::ARITH,
            false,
        );
        assert_eq!(
            YWB_RETRIES.load(Ordering::Relaxed),
            yr_before,
            "YWB_RETRIES increased on defer+nan_acc2 handoff"
        );
        assert_eq!(
            DEFER_RETRIES.load(Ordering::Relaxed),
            dr_before,
            "DEFER_RETRIES increased on defer+nan_acc2 handoff"
        );
    }

    // 2c. `nan_acc2 + exact_de` with 3 dirty uppers (Claude M1):
    //     - With `nan_defer = true` (run_begin flushes entering the run, then ACC+ACC2 reserved
    //       under `low_blocked` leaves only `v24..v29` = 6 regs inside the run).
    //     - With `nan_defer = false` (3 dirty uppers stay live & protected across `low_blocked`
    //       `exact_de` cold-operand forms, leaving `v24..v31` minus 3 = 5 regs).
    let cfg_acc2_de = Config {
        nan_acc2: true,
        exact_de: true,
        ..cfg_norm
    };
    let cfg_de_nodefer = Config {
        nan_acc2: true,
        nan_defer: false,
        exact_de: true,
        ..cfg_norm
    };
    let acc2_de_run = format!(
        "{DIRTY3_COLD_VEX}; \
         vaddps 0x40(%rbx),%ymm10,%ymm11; vmulps 0x60(%rbx),%ymm11,%ymm12; \
         vsubps 0x80(%rbx),%ymm12,%ymm13; vaddps 0xa0(%rbx),%ymm13,%ymm14; \
         vfmadd231ps 0x40(%rbx),%ymm11,%ymm14; vhaddps 0x60(%rbx),%ymm12,%ymm14; \
         vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm1,0x20(%rdi); \
         vmovdqu %ymm2,0x40(%rdi); vmovdqu %ymm14,0x60(%rdi)"
    );
    // Single raising `exact_de` ops after 3 dirty uppers (no extra dirty uppers accumulated
    // mid-block) to verify 0 `VRA_SPILLS` and 0 `YWB_RETRIES` at `low_blocked` cap 3.
    let de_nodefer_forms = [
        ("vaddps mem", "vaddps 0x40(%rbx),%ymm10,%ymm11"),
        ("vfmadd231ps mem", "vfmadd231ps 0x40(%rbx),%ymm10,%ymm11"),
        ("vhaddps mem", "vhaddps 0x40(%rbx),%ymm10,%ymm11"),
    ];
    {
        let obj = assemble(&acc2_de_run);
        let mut rng = Rng(0xacc2_de03);
        let (init, data) = mk_state(&mut rng, 4);
        let yr_before = YWB_RETRIES.load(Ordering::Relaxed);
        let dr_before = DEFER_RETRIES.load(Ordering::Relaxed);
        assert_eq_interp(
            "nan_acc2+exact_de defer",
            &obj,
            &init,
            &data,
            cfg_acc2_de,
            fl::ARITH,
            true,
        );
        assert_eq!(
            YWB_RETRIES.load(Ordering::Relaxed),
            yr_before,
            "YWB_RETRIES increased on nan_acc2+exact_de defer"
        );
        assert_eq!(
            DEFER_RETRIES.load(Ordering::Relaxed),
            dr_before,
            "DEFER_RETRIES increased on nan_acc2+exact_de defer"
        );

        for (fname, form) in de_nodefer_forms {
            let body = format!("{DIRTY3_COLD_VEX}; {form}");
            let obj = assemble(&body);
            let mut rng = Rng(0xacc2_de10 ^ fname.len() as u64);
            let (init, data) = mk_state(&mut rng, 4);
            let yr_before = YWB_RETRIES.load(Ordering::Relaxed);
            let kept_before = YWB_KEPT.load(Ordering::Relaxed);
            let spills_before = VRA_SPILLS.load(Ordering::Relaxed);
            assert_eq_interp(
                &format!("nan_acc2+exact_de 3-dirty nodefer {fname}"),
                &obj,
                &init,
                &data,
                cfg_de_nodefer,
                fl::ARITH,
                true,
            );
            assert_eq!(
                YWB_RETRIES.load(Ordering::Relaxed),
                yr_before,
                "YWB_RETRIES increased on nan_acc2+exact_de 3-dirty nodefer {fname}"
            );
            assert!(
                YWB_KEPT.load(Ordering::Relaxed) > kept_before,
                "YWB_KEPT did not advance on nan_acc2+exact_de 3-dirty nodefer {fname}"
            );
            assert_eq!(
                VRA_SPILLS.load(Ordering::Relaxed),
                spills_before,
                "VRA_SPILLS increased on nan_acc2+exact_de 3-dirty nodefer {fname} at 3 dirty uppers"
            );
        }
    }

    // 3. Explicit extra raising MMX forms with 8 dirty MMX registers.
    for (idx, &(name, form)) in EXTRA_MMX_FORMS.iter().enumerate() {
        let body = format!("{DIRTY8_MMX}; {form}; movq %mm0,0x90(%rdi)");
        let obj = assemble(&body);
        for seed in 0..2u64 {
            let mut rng = Rng(0x4d4d_5833 ^ (idx as u64).wrapping_mul(0x9e37_79b9) ^ seed);
            let (init, data) = mk_state(&mut rng, 0);
            let mr_before = MMXR_RETRIES.load(Ordering::Relaxed);
            assert_eq_interp(
                &format!("{name} seed {seed}"),
                &obj,
                &init,
                &data,
                cfg_norm,
                fl::ARITH,
                false,
            );
            assert_eq!(
                MMXR_RETRIES.load(Ordering::Relaxed),
                mr_before,
                "MMXR_RETRIES increased on {name}"
            );
        }
    }

    assert_eq!(YWB_RETRIES.load(Ordering::Relaxed), ywb_r0);
    assert_eq!(MMXR_RETRIES.load(Ordering::Relaxed), mmx_r0);
    assert!(
        YWB_KEPT.load(Ordering::Relaxed) > kept0,
        "YWB_KEPT did not advance"
    );
}

/// 9-live-YMM SATD-style butterfly self-loop (stresses `v24..v31` + `v18` + `ycache_loop` +
/// `L3::Pack`/`Pshufb`/`Phadd`/`Maddubs` + `lanes3` in-place `a1` reuse).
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

/// 12-live-YMM hpel-style kernel with a conditional diamond (stresses `v18..v23`, `region`, and
/// `unit` joins with 12 live YMM uppers).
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

/// 14-live-YMM kernel exercising all 14 pool registers (`v18..v31`) with integer, FP, FMA, and
/// memory operands (forces `v18..v23` residency, in-place reuse, and controlled spills).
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

fn kernel_configs() -> Vec<(&'static str, Config)> {
    let base_every = Config {
        vra: true,
        ywb: true,
        statemap: true,
        avxq: AVXQ_ALL,
        maddubs_keep: true,
        shuf_single: true,
        ..Config::default().with_levers("every").expect("every")
    };
    vec![
        (
            "default+vra",
            Config {
                vra: true,
                ..Config::default()
            },
        ),
        (
            "ywb+vra",
            Config {
                vra: true,
                ywb: true,
                statemap: true,
                avxq: AVXQ_ALL,
                ..Config::default()
            },
        ),
        ("every+vra", base_every),
        (
            "region+vra",
            Config {
                vra: true,
                ywb: true,
                statemap: true,
                avxq: AVXQ_ALL,
                maddubs_keep: true,
                shuf_single: true,
                ..Config::default()
                    .with_levers("every,region")
                    .expect("every,region")
            },
        ),
        (
            "unit+vra",
            Config {
                vra: true,
                ywb: true,
                statemap: true,
                avxq: AVXQ_ALL,
                maddubs_keep: true,
                shuf_single: true,
                ..Config::default()
                    .with_levers("every,unit")
                    .expect("every,unit")
            },
        ),
        (
            "exact_de+vra",
            Config {
                exact_de: true,
                ..base_every
            },
        ),
    ]
}

/// Plan §4.1 item 3: 9-, 12-, and 14-live-YMM kernels across every required config + STATEMAP_CHECK.
#[test]
fn kernels_9_12_14_live_ymms_match_interpreter_and_statemap_check() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let kernels = [
        ("9-ymm", KERNEL_9_YMM),
        ("12-ymm", KERNEL_12_YMM),
        ("14-ymm", KERNEL_14_YMM),
    ];
    let cfgs = kernel_configs();

    let inplace0 = VRA_INPLACE.load(Ordering::Relaxed);
    let spills0 = VRA_SPILLS.load(Ordering::Relaxed);
    let ywb_r0 = YWB_RETRIES.load(Ordering::Relaxed);

    for (kname, body) in kernels {
        let obj = assemble(body);
        for &(cname, cfg) in &cfgs {
            for seed in 0..3u64 {
                let mut rng = Rng(0x0912_1400 ^ seed.wrapping_mul(0x9e37_79b9));
                let (init, data) = mk_state(&mut rng, 8);
                assert_eq_interp(
                    &format!("{kname} [{cname}] seed {seed}"),
                    &obj,
                    &init,
                    &data,
                    cfg,
                    fl::ARITH,
                    cfg.exact_de,
                );
            }
        }
    }

    // Run with VMMATE_X86_STATEMAP_CHECK=1 mode enabled across the kernels.
    let checked0 = STATEMAP_CHECKED.load(Ordering::Relaxed);
    set_statemap_check(Some(true));
    let check_cfg = vra_ywb_cfg();
    for (kname, body) in kernels {
        let obj = assemble(body);
        let mut rng = Rng(0x5354_4d43);
        let (init, data) = mk_state(&mut rng, 8);
        assert_eq_interp(
            &format!("{kname} [statemap_check]"),
            &obj,
            &init,
            &data,
            check_cfg,
            fl::ARITH,
            false,
        );
    }
    set_statemap_check(None);

    assert!(
        STATEMAP_CHECKED.load(Ordering::Relaxed) > checked0,
        "STATEMAP_CHECKED did not advance"
    );
    assert!(
        VRA_INPLACE.load(Ordering::Relaxed) > inplace0,
        "VRA_INPLACE did not advance on 9/12/14-YMM kernels"
    );
    assert!(
        VRA_SPILLS.load(Ordering::Relaxed) > spills0,
        "expected controlled VRA_SPILLS on 14-YMM kernel with cap 8"
    );
    assert_eq!(YWB_RETRIES.load(Ordering::Relaxed), ywb_r0);
}

/// Plan §4.1 item 3: mid-body fault with dirty uppers resident in `v18..v23`.
/// Dirtying 14 distinct YMM uppers (`ymm0..ymm13`) places `ymm0..ymm7` in `v24..v31` and
/// `ymm8..ymm13` in `v18..v23` (newest LRU ages). At the faulting instruction, `ywb_begin` spills
/// the 6 oldest (`ymm0..ymm5` in `v24..v29`), leaving ALL SIX `v18..v23` (`ymm8..ymm13`) plus
/// `v30..v31` (`ymm6..ymm7`) dirty and named in `InsnState` at the exact fault PC.
#[test]
fn mid_body_fault_with_dirty_uppers_in_v18_v23_matches_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();

    let dirty14 = "\
        vpaddd %ymm15,%ymm0,%ymm0; vpaddd %ymm15,%ymm1,%ymm1; vpaddd %ymm15,%ymm2,%ymm2; \
        vpaddd %ymm15,%ymm3,%ymm3; vpaddd %ymm15,%ymm4,%ymm4; vpaddd %ymm15,%ymm5,%ymm5; \
        vpaddd %ymm15,%ymm6,%ymm6; vpaddd %ymm15,%ymm7,%ymm7; vpaddd %ymm15,%ymm8,%ymm8; \
        vpaddd %ymm15,%ymm9,%ymm9; vpaddd %ymm15,%ymm10,%ymm10; vpaddd %ymm15,%ymm11,%ymm11; \
        vpaddd %ymm15,%ymm12,%ymm12; vpaddd %ymm15,%ymm13,%ymm13";

    let fault_cases = [
        (
            "vmovdqu #PF",
            "vmovdqu (%rdx),%ymm14",
            0x10u64,
            Fault::PageFault,
        ),
        (
            "vaddps #PF",
            "vaddps (%rdx),%ymm14,%ymm15",
            0x10u64,
            Fault::PageFault,
        ),
        ("mov #PF", "mov (%rdx),%rax", 0x10u64, Fault::PageFault),
        (
            "vmovaps misaligned #GP",
            "vmovaps (%rdx),%ymm14",
            w.data + 0x108,
            Fault::GeneralProtection,
        ),
    ];

    let applied0 = STATEMAP_APPLIED[0].load(Ordering::Relaxed);
    let ywb_r0 = YWB_RETRIES.load(Ordering::Relaxed);
    let low_ev0 = VRA_LOW_EVICTS.load(Ordering::Relaxed);

    set_statemap_check(Some(true));
    let cfgs = [
        ("vra+ywb", vra_ywb_cfg()),
        (
            "vra+ywb+region",
            Config {
                vra: true,
                ywb: true,
                statemap: true,
                avxq: AVXQ_ALL,
                ..Config::default()
                    .with_levers("every,region")
                    .expect("every,region")
            },
        ),
    ];

    for (fname, fault_inst, rdx_val, want_fault) in fault_cases {
        let body = format!("{dirty14}; {fault_inst}; nop");
        let obj = assemble(&body);
        for seed in 0..3u64 {
            let mut rng = Rng(0xfa01_7018 ^ seed.wrapping_mul(0x9e37_79b9));
            let (mut init, data) = mk_state(&mut rng, 4);
            init.gpr[reg::RSP] = w.data + 0x8000;
            init.gpr[reg::RDX] = rdx_val;

            let mut ic = init.clone();
            let (ie, _) = run_one(
                &obj,
                &data,
                &mut ic,
                Mode::Jit,
                Config {
                    interp_only: true,
                    ..Config::default()
                },
            );
            assert_eq!(ie, Exit::Fault(want_fault), "{fname} interp exit");

            for &(cname, cfg) in &cfgs {
                let mut jc = init.clone();
                let (je, _) = run_one(&obj, &data, &mut jc, Mode::Jit, cfg);
                assert_eq!(je, ie, "{fname} [{cname}] seed {seed}: exit mismatch");
                assert_eq!(
                    jc.rip, ic.rip,
                    "{fname} [{cname}] seed {seed}: rip mismatch"
                );
                assert_eq!(
                    jc.gpr, ic.gpr,
                    "{fname} [{cname}] seed {seed}: gpr mismatch"
                );
                assert_eq!(
                    jc.flags.rflags() & fl::ARITH,
                    ic.flags.rflags() & fl::ARITH,
                    "{fname} [{cname}] seed {seed}: flags mismatch"
                );
                assert_eq!(
                    jc.xmm, ic.xmm,
                    "{fname} [{cname}] seed {seed}: xmm mismatch"
                );
                assert_eq!(
                    jc.ymmh, ic.ymmh,
                    "{fname} [{cname}] seed {seed}: ymmh mismatch (v18..v23 statemap apply!)"
                );
            }
        }
    }
    set_statemap_check(None);

    assert!(
        STATEMAP_APPLIED[0].load(Ordering::Relaxed) > applied0,
        "STATEMAP_APPLIED did not increment on mid-body page faults"
    );
    assert_eq!(
        YWB_RETRIES.load(Ordering::Relaxed),
        ywb_r0,
        "YWB_RETRIES increased on mid-body faults"
    );
    // Sanity: none of the hot faulting forms above clobber the low pool.
    assert_eq!(VRA_LOW_EVICTS.load(Ordering::Relaxed), low_ev0);
}

/// Slice 4: paired YMMH loads/spills (`LDP Q`/`STP Q` on `ST`) and paired MMX loads/stores
/// (`ADD X17, ST, #600` + `STP D`/`LDP D` on `X17` when >= 2 adjacent pairs) fire, preserve
/// `MMXWB_STORES` value semantics, pass `STATEMAP_CHECK` with 0 retries, and match `Mode::Interp`.
#[test]
fn vra_paired_ymmh_and_mmx_loads_spills_emit_pairs_and_match_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();

    let count_ops = |words: &[u32]| {
        let mut ldp_q = 0usize;
        let mut stp_q = 0usize;
        let mut stp_d_x17 = 0usize;
        let mut ldp_d_x17 = 0usize;
        for &word in words {
            let rn = (word >> 5) & 31;
            if (word & 0xffc0_0000) == 0xad40_0000 && rn == 28 {
                ldp_q += 1;
            } else if (word & 0xffc0_0000) == 0xad00_0000 && rn == 28 {
                stp_q += 1;
            } else if (word & 0xffc0_03e0) == 0x6d00_0220 {
                stp_d_x17 += 1;
            } else if (word & 0xffc0_03e0) == 0x6d40_0220 {
                ldp_d_x17 += 1;
            }
        }
        (ldp_q, stp_q, stp_d_x17, ldp_d_x17)
    };

    let words_of = |obj: &testkit::Object, cfg: Config| -> Vec<u32> {
        let code = obj.func("t");
        // SAFETY: testkit::window is mapped RW for the process lifetime; caller holds testkit::lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        block_words(cfg, w.code).expect("block_words")
    };

    let cfg = Config {
        ycache_loop: true,
        mmx_lazy: true,
        mmx_warm: true,
        mmx_loop: true,
        loop_steady: false,
        ..vra_ywb_cfg()
    };

    let sm_r0 = STATEMAP_RETRIES.load(Ordering::Relaxed);

    // 1. ycache_preamble + ycache_reconcile paired LDP Q (self-loop reading adjacent YMM0..YMM5).
    let loop_ymm = "\
        mov $4,%ecx; \
    1:  vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm3,%ymm2,%ymm2; vpaddd %ymm5,%ymm4,%ymm4; \
        dec %ecx; jnz 1b; \
        vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm2,0x20(%rdi); vmovdqu %ymm4,0x40(%rdi)";
    {
        let obj = assemble(loop_ymm);
        let loop_off = obj.sym("t") + 5; // `1:` after `mov $4,%ecx`
        let code = obj.func("t");
        // SAFETY: window is ours under testkit::lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let words = block_words(cfg, w.code + (loop_off - obj.sym("t")) as u64).expect("loop");
        let (ldp_q, _, _, _) = count_ops(&words);
        assert!(
            ldp_q >= 2,
            "expected ycache_preamble paired LDP Q (>=2), got {ldp_q}"
        );
        let mut rng = Rng(0x5041_4952_0001);
        let (init, data) = mk_state(&mut rng, 0);
        assert_eq_interp(
            "paired ycache_preamble",
            &obj,
            &init,
            &data,
            cfg,
            fl::ARITH,
            false,
        );
    }

    // 2. ywb_begin multi-spill paired STP Q (13 dirty adjacent uppers -> cap 9 spills 4 as 2 STP Q)
    //    and escape paired LDP Q (vaddps NaN escape reloads adjacent resident uppers).
    let spill_and_escape = "\
        vpaddd %ymm15,%ymm0,%ymm0; vpaddd %ymm15,%ymm1,%ymm1; vpaddd %ymm15,%ymm2,%ymm2; \
        vpaddd %ymm15,%ymm3,%ymm3; vpaddd %ymm15,%ymm4,%ymm4; vpaddd %ymm15,%ymm5,%ymm5; \
        vpaddd %ymm15,%ymm6,%ymm6; vpaddd %ymm15,%ymm7,%ymm7; vpaddd %ymm15,%ymm8,%ymm8; \
        vpaddd %ymm15,%ymm9,%ymm9; vpaddd %ymm15,%ymm10,%ymm10; vpaddd %ymm15,%ymm11,%ymm11; \
        vpaddd %ymm15,%ymm12,%ymm12; \
        vfmadd231ps 0x40(%rbx),%ymm13,%ymm14; \
        vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm1,0x20(%rdi); vmovdqu %ymm14,0x40(%rdi)";
    {
        let obj = assemble(spill_and_escape);
        let words = words_of(&obj, cfg);
        let (ldp_q, stp_q, _, _) = count_ops(&words);
        assert!(stp_q >= 2, "expected ywb_begin paired STP Q, got {stp_q}");
        assert!(ldp_q >= 2, "expected escape paired LDP Q, got {ldp_q}");
        for seed in 0..4u64 {
            let mut rng = Rng(0x5041_4952_0002 ^ seed.wrapping_mul(0x9e37_79b9));
            let (init, data) = mk_state(&mut rng, 2); // high NaN rate to exercise escape path
            assert_eq_interp(
                &format!("paired ywb_begin+escape seed {seed}"),
                &obj,
                &init,
                &data,
                cfg,
                fl::ARITH,
                false,
            );
        }
    }

    // 3. MMX mflush paired STP D via X17 (>=2 adjacent pairs), preserving MMXWB_STORES value count
    //    and passing STATEMAP_CHECK with 0 retries.
    let mmx_flush_body = "\
        paddw %mm1,%mm0; psubw %mm2,%mm1; paddb %mm3,%mm2; pxor %mm4,%mm3; \
        paddd %mm5,%mm4; psubd %mm6,%mm5; emms; \
        movq %mm0,0x00(%rdi); movq %mm5,0x08(%rdi)";
    {
        let obj = assemble(mmx_flush_body);
        let ms0 = MMXWB_STORES.load(Ordering::Relaxed);
        let words = words_of(&obj, cfg);
        let ms_delta = MMXWB_STORES.load(Ordering::Relaxed) - ms0;
        let (_, _, stp_d_x17, _) = count_ops(&words);
        // All 6 MMX writes (`mm0..mm5`) are deferred under mmx_lazy+mmxr -> 3 paired STP D
        // instructions = 6 MMXWB_STORES value counts.
        assert!(
            stp_d_x17 >= 3,
            "expected mflush paired STP D via X17 (>=3), got {stp_d_x17}"
        );
        assert_eq!(
            ms_delta, 6,
            "MMXWB_STORES must count all 6 stored MMX values (not 3 STP D insts), got {ms_delta}"
        );
        let mut rng = Rng(0x5041_4952_0003);
        let (init, data) = mk_state(&mut rng, 0);
        assert_eq_interp(
            "paired mflush STP D",
            &obj,
            &init,
            &data,
            cfg,
            fl::ARITH,
            false,
        );
    }

    // 4. MMX pool_reload paired LDP D via X17 (warm MMX self-loop keeping 6 adjacent MMX copies).
    let mmx_reload_loop = "\
        mov $4,%ecx; \
    1:  paddw %mm1,%mm0; psubw %mm2,%mm1; paddb %mm3,%mm2; pxor %mm4,%mm3; \
        paddd %mm5,%mm4; psubd %mm0,%mm5; add $-1,%ecx; jnz 1b; \
        movq %mm0,0x00(%rdi); movq %mm5,0x08(%rdi)";
    {
        let obj = assemble(mmx_reload_loop);
        let loop_off = obj.sym("t") + 5;
        let code = obj.func("t");
        // SAFETY: window is ours under testkit::lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let words = block_words(cfg, w.code + (loop_off - obj.sym("t")) as u64).expect("mmxloop");
        let (_, _, stp_d_x17, ldp_d_x17) = count_ops(&words);
        assert!(
            stp_d_x17 >= 2 && ldp_d_x17 >= 2,
            "expected MMX loop paired STP D ({stp_d_x17}) and pool_reload LDP D ({ldp_d_x17}) via X17"
        );
        let mut rng = Rng(0x5041_4952_0004);
        let (init, data) = mk_state(&mut rng, 0);
        assert_eq_interp(
            "paired pool_reload LDP D",
            &obj,
            &init,
            &data,
            cfg,
            fl::ARITH,
            false,
        );
    }

    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        sm_r0,
        "STATEMAP_RETRIES increased on paired X17 MMX/YMMH loads/stores"
    );
}

/// 8-MMX + memory-operand `MMXLOOP` self-loop that forces at least one MMX
/// copy into `v18..v23` under `vra=true` (when `mm0..mm6` occupy `v24..v30` and a memory operand
/// pins `v31`, `mm7` lands in `v18`; pass 2 `warm_place` then reloads `mm7` into `v18` while `i0`
/// does not touch `mm7`, which panicked the old debug guard). Asserts `v18..v23` residency in the
/// emitted loop block, `MMX_LOOP_HEADS` / `MMX_STEADY_HEADS` engagement, 0 retries, and exact
/// interpreter match.
#[test]
fn vra_mmxloop_8_mmx_mem_forces_v18_v23_residency() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // `mm1..mm7` + `mm0` fill all 8 high slots `v24..v31` before `movq 0x40(%rsi),%mm7`, so
    // `movq`'s `ytmp()` MUST allocate empty `v18` and place `mm7` in `v18`! At the back edge
    // `mm7` sits in `v18`, so pass 2 `warm_place` reloads `mm7` into `v18` before `i0`
    // (`paddw %mm1,%mm0`), which does not touch `mm7` (the exact trigger).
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
    let obj = assemble(body);
    let code = obj.func("t");
    // Find byte offset of loop label `1:` (first instruction after `mov $6,%ecx`, opcode 0xb9 ..).
    let loop_off = code
        .windows(5)
        .position(|b| b == [0xb9, 0x06, 0x00, 0x00, 0x00])
        .expect("mov $6,%ecx")
        + 5;

    let base = Config {
        vra: true,
        ywb: true,
        statemap: true,
        flags2: true,
        fault_flags: true,
        avxq: AVXQ_ALL,
        mmx_lazy: true,
        mmxv: true,
        mmxwb: true,
        mmxr: true,
        mmx_warm: true,
        mmx_loop: true,
        nzcv_carrier: true,
        ..Config::default()
    };
    let cfgs = [
        (
            "vra+mmxloop+steady",
            Config {
                mmx_warm: true,
                mmx_loop: true,
                loop_steady: true,
                ..base
            },
        ),
        (
            "vra+mmxloop-nosteady",
            Config {
                mmx_warm: true,
                mmx_loop: true,
                loop_steady: false,
                ..base
            },
        ),
    ];

    let mmx_r0 = MMXR_RETRIES.load(Ordering::Relaxed);
    let w = testkit::window();
    for (cname, cfg) in cfgs {
        let mut rng = Rng(0x4d4d_1823 ^ cfg.loop_steady as u64);
        let (init, data) = mk_state(&mut rng, 0);
        let ml0 = MMX_LOOP_HEADS.load(Ordering::Relaxed);
        let ms0 = MMX_STEADY_HEADS.load(Ordering::Relaxed);
        let mw0 = MMX_WARM_HEADS.load(Ordering::Relaxed);

        assert_eq_interp(cname, &obj, &init, &data, cfg, fl::ARITH, false);

        if !cfg.loop_steady {
            assert!(
                MMX_LOOP_HEADS.load(Ordering::Relaxed) > ml0
                    && MMX_WARM_HEADS.load(Ordering::Relaxed) > mw0,
                "{cname}: expected MMX_LOOP_HEADS + MMX_WARM_HEADS to fire"
            );
        } else {
            assert!(
                MMX_STEADY_HEADS.load(Ordering::Relaxed) > ms0
                    || MMX_LOOP_HEADS.load(Ordering::Relaxed) > ml0,
                "{cname}: expected MMX_STEADY_HEADS or MMX_LOOP_HEADS to fire"
            );
        }

        // Inspect emitted words of the self-loop block and assert an MMX reload/flush targets
        // v18..v23 (`LDP/STP D [X17, #off]` or `VLDR/VSTR D [ST, #off]` with Rt/Rt2 in 18..=23).
        // SAFETY: window is ours under testkit::lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let words = block_words(cfg, w.code + loop_off as u64).expect("loop block words");
        let low_mmx_mem = words.iter().any(|&word| {
            let pair = (word & 0xffc0_03e0) == 0x6d40_0220 || (word & 0xffc0_03e0) == 0x6d00_0220;
            let single = (word & 0xffc0_03e0) == 0xfd40_0380 || (word & 0xffc0_03e0) == 0xfd00_0380;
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
            "{cname}: expected an MMX copy in v18..v23 inside the MMXLOOP block (len={}, \
             mmx_mem={:?})",
            words.len(),
            words
                .iter()
                .filter(|&&word| {
                    (word & 0xffc0_03e0) == 0x6d40_0220
                        || (word & 0xffc0_03e0) == 0x6d00_0220
                        || (word & 0xffc0_03e0) == 0xfd40_0380
                        || (word & 0xffc0_03e0) == 0xfd00_0380
                })
                .map(|w| format!("{w:#010x}"))
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(MMXR_RETRIES.load(Ordering::Relaxed), mmx_r0);
}

/// Review Claude M2: table-driven VEX op × width (128/256) × operand kind (reg/mem) matrix under
/// `vra = true` across all 4 combinations of `native_forms ∈ {false, true}` × `exact_de ∈
/// {false, true}`, preceded by 12 dirty YMM uppers so `v18..v23` AND `v24..v31` are live. Any
/// missing entry in `clobbers_low_pool` triggers the `Tr::one` debug effects guard mechanically.
#[test]
fn vra_vex_op_matrix_exercises_clobbers_low_pool_and_debug_guard() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // 12 dirty uppers (`ymm0..ymm11`) fill both v24..v31 (8) and v18..v21 (4) before each form.
    const DIRTY12: &str = "\
        vpaddd %ymm0,%ymm0,%ymm0; vpaddd %ymm0,%ymm1,%ymm1; vpaddd %ymm0,%ymm2,%ymm2; \
        vpaddd %ymm0,%ymm3,%ymm3; vpaddd %ymm0,%ymm4,%ymm4; vpaddd %ymm0,%ymm5,%ymm5; \
        vpaddd %ymm0,%ymm6,%ymm6; vpaddd %ymm0,%ymm7,%ymm7; vpaddd %ymm0,%ymm8,%ymm8; \
        vpaddd %ymm0,%ymm9,%ymm9; vpaddd %ymm0,%ymm10,%ymm10; vpaddd %ymm0,%ymm11,%ymm11";

    const MATRIX: &[(&str, &str)] = &[
        // Zero idioms (128/256)
        ("zero128", "vpxor %xmm12,%xmm12,%xmm12"),
        ("zero256", "vpxor %ymm12,%ymm12,%ymm12"),
        // Moves (reg, load, store; 128/256)
        ("mov128_reg", "vmovdqu %xmm12,%xmm13"),
        ("mov256_reg", "vmovdqu %ymm12,%ymm13"),
        ("mov128_ld", "vmovdqu 0x40(%rbx),%xmm13"),
        ("mov256_ld", "vmovdqu 0x40(%rbx),%ymm13"),
        ("mov128_st", "vmovdqu %xmm12,0x80(%rdi)"),
        ("mov256_st", "vmovdqu %ymm12,0x80(%rdi)"),
        ("lddqu256", "vlddqu 0x40(%rbx),%ymm13"),
        // Scalar / GPR / mask moves & extracts (128 + 256)
        ("movss_reg", "vmovss %xmm12,%xmm13,%xmm14"),
        ("movss_ld", "vmovss 0x40(%rbx),%xmm14"),
        ("movss_st", "vmovss %xmm12,0x80(%rdi)"),
        ("movsd_ld", "vmovsd 0x40(%rbx),%xmm14"),
        ("movsd_st", "vmovsd %xmm12,0x80(%rdi)"),
        ("movd_gpr_ld", "vmovd %eax,%xmm14"),
        ("movd_gpr_st", "vmovd %xmm12,%eax"),
        ("movq_reg", "vmovq %xmm12,%xmm14"),
        ("movq_ld", "vmovq 0x40(%rbx),%xmm14"),
        ("movq_st", "vmovq %xmm12,0x80(%rdi)"),
        ("movlps_st", "vmovlps %xmm12,0x80(%rdi)"),
        ("movhps_st", "vmovhps %xmm12,0x80(%rdi)"),
        ("pextrw_gpr", "vpextrw $3,%xmm12,%eax"),
        ("pextrd_gpr", "vpextrd $1,%xmm12,%eax"),
        ("extractps_gpr", "vextractps $2,%xmm12,%eax"),
        ("movmskps_128", "vmovmskps %xmm12,%eax"),
        ("movmskps_256", "vmovmskps %ymm12,%eax"),
        ("movmskpd_256", "vmovmskpd %ymm12,%eax"),
        ("pmovmskb_128", "vpmovmskb %xmm12,%eax"),
        ("pmovmskb_256", "vpmovmskb %ymm12,%eax"),
        // Compare / test / string
        ("ucomiss_reg", "vucomiss %xmm12,%xmm13"),
        ("ucomisd_mem", "vucomisd 0x40(%rbx),%xmm13"),
        ("ptest_128", "vptest %xmm12,%xmm13"),
        ("ptest_256", "vptest 0x40(%rbx),%ymm13"),
        ("pcmpistri", "vpcmpistri $0x08,0x40(%rbx),%xmm13"),
        // Conversions (128/256, reg/mem)
        ("cvtdq2pd_128", "vcvtdq2pd %xmm12,%xmm13"),
        ("cvtdq2pd_256", "vcvtdq2pd %xmm12,%ymm13"),
        ("cvtdq2ps_256", "vcvtdq2ps 0x40(%rbx),%ymm13"),
        ("cvtps2dq_128", "vcvtps2dq %xmm12,%xmm13"),
        ("cvtps2dq_256", "vcvtps2dq 0x40(%rbx),%ymm13"),
        ("cvttps2dq_256", "vcvttps2dq 0x40(%rbx),%ymm13"),
        ("cvtpd2dq_128", "vcvtpd2dq %xmm12,%xmm13"),
        ("cvtpd2dq_256", "vcvtpd2dq %ymm12,%xmm13"),
        ("cvtps2pd_128", "vcvtps2pd 0x40(%rbx),%xmm13"),
        ("cvtps2pd_256", "vcvtps2pd 0x40(%rbx),%ymm13"),
        ("cvtpd2ps_128", "vcvtpd2psx 0x40(%rbx),%xmm13"),
        ("cvtpd2ps_256", "vcvtpd2psy 0x40(%rbx),%xmm13"),
        ("cvtps2ph_128", "vcvtps2ph $0,%xmm12,%xmm13"),
        ("cvtps2ph_256", "vcvtps2ph $0,%ymm12,%xmm13"),
        ("cvtsi2ss_gpr", "vcvtsi2ss %eax,%xmm12,%xmm13"),
        ("cvtss2si_gpr", "vcvtss2si %xmm12,%eax"),
        // Permutes, shuffles, broadcasts, inserts/extracts
        ("vpermilps_imm_128", "vpermilps $0x1b,%xmm12,%xmm13"),
        ("vpermilps_imm_256", "vpermilps $0x1b,0x40(%rbx),%ymm13"),
        ("vpermilps_var_256", "vpermilps 0x40(%rbx),%ymm12,%ymm13"),
        ("vpermilpd_imm_256", "vpermilpd $0x05,%ymm12,%ymm13"),
        ("vpermilpd_var_128", "vpermilpd %xmm12,%xmm13,%xmm14"),
        ("vpermilpd_var_256", "vpermilpd 0x40(%rbx),%ymm12,%ymm13"),
        ("vpermd_reg", "vpermd %ymm12,%ymm13,%ymm14"),
        ("vpermd_mem", "vpermd 0x40(%rbx),%ymm12,%ymm13"),
        ("vpermq_imm", "vpermq $0x4e,0x40(%rbx),%ymm13"),
        (
            "vperm2i128_mem",
            "vperm2i128 $0x21,0x40(%rbx),%ymm12,%ymm13",
        ),
        ("vbroadcastss_256", "vbroadcastss 0x40(%rbx),%ymm13"),
        ("vbroadcasti128", "vbroadcasti128 0x40(%rbx),%ymm13"),
        ("vextracti128_reg", "vextracti128 $1,%ymm12,%xmm13"),
        ("vextracti128_mem", "vextracti128 $1,%ymm12,0x80(%rdi)"),
        ("vinserti128_mem", "vinserti128 $1,0x40(%rbx),%ymm12,%ymm13"),
        // L3 + legacy lanes (128/256, reg/mem)
        ("vpaddw_128", "vpaddw %xmm12,%xmm13,%xmm14"),
        ("vpaddw_256_mem", "vpaddw 0x40(%rbx),%ymm12,%ymm13"),
        ("vpabsw_256", "vpabsw %ymm12,%ymm13"),
        ("vpmulhrsw_256", "vpmulhrsw 0x40(%rbx),%ymm12,%ymm13"),
        ("vpmulhw_256", "vpmulhw 0x40(%rbx),%ymm12,%ymm13"),
        ("vpmaddwd_256", "vpmaddwd 0x40(%rbx),%ymm12,%ymm13"),
        ("vpsadbw_256", "vpsadbw 0x40(%rbx),%ymm12,%ymm13"),
        ("vpmaddubsw_128", "vpmaddubsw %xmm12,%xmm13,%xmm14"),
        ("vpmaddubsw_256_mem", "vpmaddubsw 0x40(%rbx),%ymm12,%ymm13"),
        ("vpacksswb_256", "vpacksswb 0x40(%rbx),%ymm12,%ymm13"),
        ("vpackuswb_128", "vpackuswb %xmm12,%xmm13,%xmm14"),
        ("vpshufb_128", "vpshufb %xmm12,%xmm13,%xmm14"),
        ("vpshufb_256_mem", "vpshufb 0x40(%rbx),%ymm12,%ymm13"),
        ("vphaddw_256", "vphaddw %ymm12,%ymm13,%ymm14"),
        ("vphsubsw_256_mem", "vphsubsw 0x40(%rbx),%ymm12,%ymm13"),
        ("vpalignr_256", "vpalignr $4,0x40(%rbx),%ymm12,%ymm13"),
        ("vpblendw_256", "vpblendw $0xaa,0x40(%rbx),%ymm12,%ymm13"),
        ("vblendps_256", "vblendps $0x55,0x40(%rbx),%ymm12,%ymm13"),
        ("vblendvps_128", "vblendvps %xmm14,%xmm12,%xmm13,%xmm15"),
        (
            "vblendvps_256_mem",
            "vblendvps %ymm14,0x40(%rbx),%ymm12,%ymm13",
        ),
        ("vpblendvb_256", "vpblendvb %ymm14,%ymm12,%ymm13,%ymm15"),
        ("vpshufd_256", "vpshufd $0x1b,0x40(%rbx),%ymm13"),
        ("vshufps_256", "vshufps $0x1b,0x40(%rbx),%ymm12,%ymm13"),
        ("vpunpcklbw_256", "vpunpcklbw 0x40(%rbx),%ymm12,%ymm13"),
        ("vpinsrd_128", "vpinsrd $1,0x40(%rbx),%xmm12,%xmm13"),
        ("vinsertps_128", "vinsertps $0x10,0x40(%rbx),%xmm12,%xmm13"),
        ("vphminposuw_128", "vphminposuw 0x40(%rbx),%xmm13"),
        ("vpsignw_256", "vpsignw 0x40(%rbx),%ymm12,%ymm13"),
        // Variable & immediate shifts
        ("vpsllw_imm_256", "vpsllw $3,%ymm12,%ymm13"),
        ("vpsllvd_128", "vpsllvd %xmm12,%xmm13,%xmm14"),
        ("vpsllvd_256_mem", "vpsllvd 0x40(%rbx),%ymm12,%ymm13"),
        ("vpsrlvd_256_mem", "vpsrlvd 0x40(%rbx),%ymm12,%ymm13"),
        ("vpsravd_256_mem", "vpsravd 0x40(%rbx),%ymm12,%ymm13"),
        // FP packed, scalar, FMA, Hadd, Addsub, Dp, Sqrt, Rcp, MinMax, Cmp
        ("vaddps_128", "vaddps %xmm12,%xmm13,%xmm14"),
        ("vaddps_256_mem", "vaddps 0x40(%rbx),%ymm12,%ymm13"),
        ("vdivpd_256_mem", "vdivpd 0x40(%rbx),%ymm12,%ymm13"),
        ("vaddss_mem", "vaddss 0x40(%rbx),%xmm12,%xmm13"),
        ("vfmadd231ps_128", "vfmadd231ps %xmm12,%xmm13,%xmm14"),
        (
            "vfmadd231ps_256_mem",
            "vfmadd231ps 0x40(%rbx),%ymm12,%ymm13",
        ),
        ("vhaddps_128", "vhaddps %xmm12,%xmm13,%xmm14"),
        ("vhaddps_256_mem", "vhaddps 0x40(%rbx),%ymm12,%ymm13"),
        ("vaddsubps_128", "vaddsubps %xmm12,%xmm13,%xmm14"),
        ("vaddsubps_256_mem", "vaddsubps 0x40(%rbx),%ymm12,%ymm13"),
        ("vdpps_128", "vdpps $0xf1,%xmm12,%xmm13,%xmm14"),
        ("vdpps_256_mem", "vdpps $0xf1,0x40(%rbx),%ymm12,%ymm13"),
        ("vsqrtps_256_mem", "vsqrtps 0x40(%rbx),%ymm13"),
        ("vrcpps_256", "vrcpps %ymm12,%ymm13"),
        ("vmaxps_256_mem", "vmaxps 0x40(%rbx),%ymm12,%ymm13"),
        ("vcmpltps_256_mem", "vcmpltps 0x40(%rbx),%ymm12,%ymm13"),
        ("vmovsldup_256", "vmovsldup 0x40(%rbx),%ymm13"),
        ("vzeroupper", "vzeroupper"),
    ];

    let base = Config {
        vra: true,
        ywb: true,
        statemap: true,
        avxq: AVXQ_ALL,
        maddubs_keep: true,
        shuf_single: true,
        ..Config::default()
    };

    for (idx, &(name, form)) in MATRIX.iter().enumerate() {
        let body = format!(
            "{DIRTY12}; {form}; \
             vmovdqu %ymm0,0x00(%rdi); vmovdqu %ymm11,0x20(%rdi); vmovdqu %ymm13,0x40(%rdi)"
        );
        let obj = assemble(&body);
        let mut rng = Rng(0x6d61_7472 ^ (idx as u64).wrapping_mul(0x9e37_79b9));
        let (init, data) = mk_state(&mut rng, 4);
        for native_forms in [false, true] {
            for exact_de in [false, true] {
                let cfg = Config {
                    native_forms,
                    exact_de,
                    ..base
                };
                assert_eq_interp(
                    &format!("matrix {name} [nf={native_forms},de={exact_de}]"),
                    &obj,
                    &init,
                    &data,
                    cfg,
                    fl::ARITH,
                    exact_de,
                );
            }
        }
    }
}

/// `YCache::victim()` exhaustion must not panic (fatal under `panic=abort`).
/// 1. Forced exhaustion at representative VEX and MMX instructions (covering `escape`,
///    `lanes3_vra`/`Maddubs`, `Vpermil(8)`, `P4::ShrE`, and MMX) with 12 dirty YMM uppers resident
///    verifies `translate_with` discards the pass, routes the instruction to the helper path,
///    passes `STATEMAP_CHECK` with 0 retries, and matches `Mode::Interp` bit for bit.
/// 2. Natural 16-live-YMM high-pressure stress across raising VEX + `vshufps` + `vblendvps` +
///    `vfmadd231ps` + `nan_acc2 + exact_de` translates and executes without panic and matches
///    `Mode::Interp`.
#[test]
fn vra_pool_exhaustion_falls_back_without_panic_and_matches_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();

    struct ResetHook;
    impl Drop for ResetHook {
        fn drop(&mut self) {
            set_force_pool_exhaust_at(0);
            set_statemap_check(None);
        }
    }
    let _reset = ResetHook;

    const DIRTY12: &str = "\
        vpaddd %ymm0,%ymm0,%ymm0\n\
        vpaddd %ymm0,%ymm1,%ymm1\n\
        vpaddd %ymm0,%ymm2,%ymm2\n\
        vpaddd %ymm0,%ymm3,%ymm3\n\
        vpaddd %ymm0,%ymm4,%ymm4\n\
        vpaddd %ymm0,%ymm5,%ymm5\n\
        vpaddd %ymm0,%ymm6,%ymm6\n\
        vpaddd %ymm0,%ymm7,%ymm7\n\
        vpaddd %ymm0,%ymm8,%ymm8\n\
        vpaddd %ymm0,%ymm9,%ymm9\n\
        vpaddd %ymm0,%ymm10,%ymm10\n\
        vpaddd %ymm0,%ymm11,%ymm11\n";

    let forced_cases: &[(&str, &str)] = &[
        ("vaddps_mem_escape", "vaddps 0x40(%rbx),%ymm12,%ymm13\n"),
        ("vpmaddubsw_lanes3", "vpmaddubsw %ymm11,%ymm12,%ymm13\n"),
        ("vpermilpd_vec", "vpermilpd %ymm11,%ymm12,%ymm13\n"),
        ("vpsrlvd_shre", "vpsrlvd %ymm11,%ymm12,%ymm13\n"),
        ("mmx_paddw", "paddw %mm1,%mm0\n"),
    ];

    set_statemap_check(Some(true));
    let sm_r0 = STATEMAP_RETRIES.load(Ordering::Relaxed);
    let cfg = vra_ywb_cfg();
    let prefix_len = assemble(DIRTY12).func("t").len() as u64;
    let hit_rip = w.code + prefix_len;

    for (idx, &(name, hit_inst)) in forced_cases.iter().enumerate() {
        let body = format!(
            "{DIRTY12}{hit_inst}\
             vpaddd %ymm13,%ymm0,%ymm0\n\
             vmovdqu %ymm0,0x00(%rdi)\n\
             vmovdqu %ymm11,0x20(%rdi)\n\
             vmovdqu %ymm13,0x40(%rdi)\n\
             movq %mm0,0x60(%rdi)"
        );
        let obj = assemble(&body);

        let mut rng = Rng(0xe000_0907 ^ (idx as u64).wrapping_mul(0x9e37_79b9));
        let (init, data) = mk_state(&mut rng, 4);

        let fb0 = pool_exhaust_fallbacks();
        set_force_pool_exhaust_at(hit_rip);
        assert_eq_interp(
            &format!("forced exhaust {name}"),
            &obj,
            &init,
            &data,
            cfg,
            fl::ARITH,
            false,
        );
        set_force_pool_exhaust_at(0);
        assert!(
            pool_exhaust_fallbacks() > fb0,
            "{name}: expected pool_exhaust_fallbacks to advance at {hit_rip:#x}"
        );
    }

    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        sm_r0,
        "STATEMAP_RETRIES increased on pool-exhaustion fallback"
    );

    // 2. Natural 16-live-YMM high-pressure stress across raising FP, shuffles, blends, FMA, and
    //    low-pool-blocking forms with nan_acc2 + exact_de enabled.
    let stress16 = "\
        vmovdqu 0x00(%rsi),%ymm0; vmovdqu 0x20(%rsi),%ymm1; vmovdqu 0x40(%rsi),%ymm2; \
        vmovdqu 0x60(%rsi),%ymm3; vmovdqu 0x80(%rsi),%ymm4; vmovdqu 0xa0(%rsi),%ymm5; \
        vmovdqu 0xc0(%rsi),%ymm6; vmovdqu 0xe0(%rsi),%ymm7; vmovdqu 0x100(%rsi),%ymm8; \
        vmovdqu 0x120(%rsi),%ymm9; vmovdqu 0x140(%rsi),%ymm10; vmovdqu 0x160(%rsi),%ymm11; \
        vmovdqu 0x180(%rsi),%ymm12; vmovdqu 0x1a0(%rsi),%ymm13; vmovdqu 0x1c0(%rsi),%ymm14; \
        vmovdqu 0x1e0(%rsi),%ymm15; \
        vpaddd %ymm1,%ymm0,%ymm0; vpaddd %ymm2,%ymm1,%ymm1; vpaddd %ymm3,%ymm2,%ymm2; \
        vpaddd %ymm4,%ymm3,%ymm3; vpaddd %ymm5,%ymm4,%ymm4; vpaddd %ymm6,%ymm5,%ymm5; \
        vpaddd %ymm7,%ymm6,%ymm6; vpaddd %ymm8,%ymm7,%ymm7; vpaddd %ymm9,%ymm8,%ymm8; \
        vpaddd %ymm10,%ymm9,%ymm9; vpaddd %ymm11,%ymm10,%ymm10; vpaddd %ymm12,%ymm11,%ymm11; \
        vpaddd %ymm13,%ymm12,%ymm12; vpaddd %ymm14,%ymm13,%ymm13; vpaddd %ymm15,%ymm14,%ymm14; \
        vpaddd %ymm0,%ymm15,%ymm15; \
        vaddps 0x40(%rbx),%ymm0,%ymm1; vmulps 0x60(%rbx),%ymm2,%ymm3; \
        vfmadd231ps 0x80(%rbx),%ymm4,%ymm5; vshufps $0x4e,%ymm6,%ymm7,%ymm8; \
        vblendvps %ymm9,%ymm10,%ymm11,%ymm12; vpermilpd %ymm13,%ymm14,%ymm15; \
        vpsrlvd %ymm1,%ymm3,%ymm5; vpmaddubsw %ymm7,%ymm9,%ymm11; \
        vmovdqu %ymm1,0x00(%rdi); vmovdqu %ymm5,0x20(%rdi); vmovdqu %ymm8,0x40(%rdi); \
        vmovdqu %ymm11,0x60(%rdi); vmovdqu %ymm12,0x80(%rdi); vmovdqu %ymm15,0xa0(%rdi)";
    let obj16 = assemble(stress16);
    let stress_cfgs = [
        ("stress16 vra+ywb", cfg),
        (
            "stress16 vra+ywb+nan_acc2+exact_de",
            Config {
                nan_acc2: true,
                exact_de: true,
                ..cfg
            },
        ),
    ];
    for (cname, scfg) in stress_cfgs {
        for seed in 0..3u64 {
            let mut rng = Rng(0x1616_0907 ^ seed.wrapping_mul(0x9e37_79b9));
            let (init, data) = mk_state(&mut rng, 4);
            assert_eq_interp(
                &format!("{cname} seed {seed}"),
                &obj16,
                &init,
                &data,
                scfg,
                fl::ARITH,
                scfg.exact_de,
            );
        }
    }
}

/// Round-3 L2 slot-0 aliasing test: for every form family that allocates after pinning a source
/// operand in slot 0 (`v18 = pool(0)` under VRA), arrange preceding code so the instruction's
/// source ALREADY occupies `v18 = pool(0)`, assert that via `last_exhaust_slot0()`, force pool
/// exhaustion (`set_force_pool_exhaust_at`) so `yalloc` returns slot 0 aliasing the pinned source,
/// and verify no release/debug panic, `pool_exhaust_fallbacks()` advances, `STATEMAP_CHECK` passes
/// with 0 retries, and results match `Mode::Interp`.
#[test]
fn vra_slot0_aliasing_exhaustion_matches_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();

    struct ResetHook;
    impl Drop for ResetHook {
        fn drop(&mut self) {
            set_force_pool_exhaust_at(0);
            set_statemap_check(None);
        }
    }
    let _reset = ResetHook;

    // Loads ymm0..ymm7 into v24..v31 (high slots filled first) and ymm8 into v18 (slot 0!).
    const PLACE_YMM8_SLOT0: &str = "\
        vmovdqu 0x00(%rsi),%ymm0\n\
        vmovdqu 0x20(%rsi),%ymm1\n\
        vmovdqu 0x40(%rsi),%ymm2\n\
        vmovdqu 0x60(%rsi),%ymm3\n\
        vmovdqu 0x80(%rsi),%ymm4\n\
        vmovdqu 0xa0(%rsi),%ymm5\n\
        vmovdqu 0xc0(%rsi),%ymm6\n\
        vmovdqu 0xe0(%rsi),%ymm7\n\
        vmovdqu 0x100(%rsi),%ymm8\n";

    // Clean reads place ymm0..ymm7 in v24..v31 and ymm8 CLEAN in v18 (slot 0) so `defer_acc`
    // runs can begin with `yc.dirty == 0` while ymm8 occupies slot 0.
    const PLACE_YMM8_SLOT0_CLEAN: &str = "\
        vmovdqu %ymm0,0x00(%rdi)\n\
        vmovdqu %ymm1,0x20(%rdi)\n\
        vmovdqu %ymm2,0x40(%rdi)\n\
        vmovdqu %ymm3,0x60(%rdi)\n\
        vmovdqu %ymm4,0x80(%rdi)\n\
        vmovdqu %ymm5,0xa0(%rdi)\n\
        vmovdqu %ymm6,0xc0(%rdi)\n\
        vmovdqu %ymm7,0xe0(%rdi)\n\
        vmovdqu %ymm8,0x100(%rdi)\n";

    // Enter mmx_run first (`paddw %mm7,%mm7`), then fill v24..v31 with mm0..mm7 so
    // `movq 0x40(%rsi),%mm0` allocates `ytmp()` into empty slot 0 (v18), and `movq %mm0,%mm1`
    // shares slot 0 between mm0 and mm1 so `mm_sole(v18, 0)` is false and `paddw %mm2,%mm0`
    // MUST call `ytmp()` while reading mm0 from v18 = pool(0).
    const PLACE_MM0_SLOT0: &str = "\
        paddw %mm7,%mm7\n\
        movq 0x00(%rsi),%mm0\n\
        movq 0x08(%rsi),%mm1\n\
        movq 0x10(%rsi),%mm2\n\
        movq 0x18(%rsi),%mm3\n\
        movq 0x20(%rsi),%mm4\n\
        movq 0x28(%rsi),%mm5\n\
        movq 0x30(%rsi),%mm6\n\
        movq 0x38(%rsi),%mm7\n\
        movq 0x40(%rsi),%mm0\n\
        movq %mm0,%mm1\n";

    set_statemap_check(Some(true));
    let sm_r0 = STATEMAP_RETRIES.load(Ordering::Relaxed);
    let base_cfg = vra_ywb_cfg();
    let cfg_nan_nodefer = Config {
        exact_nan: true,
        nan_defer: false,
        ..base_cfg
    };
    let cfg_defer_acc2 = Config {
        exact_nan: true,
        nan_defer: true,
        nan_acc2: true,
        ..base_cfg
    };
    let cfg_native = Config {
        native_forms: true,
        exact_de: false,
        ..base_cfg
    };

    // 1. VEX families where ymm8 ALREADY sits in slot 0 (v18). `expect_slot0` is true for every
    //    form that keeps `v18..v23` live into `inst()` (false only for `clobbers_low_pool` forms
    //    whose `vra_low_evict` intentionally clears `v18..v23` first).
    let ymm8_prefix_len = assemble(PLACE_YMM8_SLOT0).func("t").len() as u64;
    let ymm8_cases: &[(&str, &str, Config, bool)] = &[
        // lanes3 / lanes3_vra in-place (`a1 = ymm8` in v18, allocates b1/mask/t in slot 0)
        (
            "lanes3_vra_inplace_maddubs",
            "vpmaddubsw %ymm13,%ymm8,%ymm8\n",
            base_cfg,
            true,
        ),
        (
            "lanes3_vra_inplace_addw",
            "vpaddw %ymm13,%ymm8,%ymm8\n",
            base_cfg,
            true,
        ),
        (
            "lanes3_vra_phsubw",
            "vphsubw %ymm13,%ymm8,%ymm8\n",
            base_cfg,
            true,
        ),
        // Vpermil(8): ctl = ymm8 in v18, and data = ymm8 in v18
        (
            "vpermilpd_ctl_slot0",
            "vpermilpd %ymm8,%ymm12,%ymm13\n",
            base_cfg,
            true,
        ),
        (
            "vpermilpd_data_slot0",
            "vpermilpd %ymm12,%ymm8,%ymm13\n",
            base_cfg,
            true,
        ),
        // P4 ShrE: shift count = ymm8 in v18, and data = ymm8 in v18
        (
            "vpsrlvd_cnt_slot0",
            "vpsrlvd %ymm8,%ymm12,%ymm13\n",
            base_cfg,
            true,
        ),
        (
            "vpsrlvd_data_slot0",
            "vpsrlvd %ymm12,%ymm8,%ymm13\n",
            base_cfg,
            true,
        ),
        // any_nan2 path (exact_nan without defer_nan): a1 = ymm8 in v18
        (
            "any_nan2_vaddps_slot0",
            "vaddps %ymm12,%ymm8,%ymm13\n",
            cfg_nan_nodefer,
            true,
        ),
        // escape paths: FMA and VADDSUBPS keep ymm8 in v18; VDPPS/VCVTPS2DQ evict low pool first
        (
            "escape_fma_slot0",
            "vfmadd231ps 0x40(%rbx),%ymm8,%ymm13\n",
            base_cfg,
            true,
        ),
        (
            "escape_addsub_slot0",
            "vaddsubps %ymm12,%ymm8,%ymm13\n",
            base_cfg,
            true,
        ),
        (
            "escape_vdpps_low_evict",
            "vdpps $0xf1,%ymm8,%ymm12,%ymm13\n",
            cfg_native,
            false,
        ),
        (
            "escape_vcvtps2dq_low_evict",
            "vcvtps2dq %ymm8,%ymm13\n",
            cfg_native,
            false,
        ),
        // Vzero with ymm8 in v18 (tests Op::Vzero ytmp + forget bailout)
        ("vzeroupper_slot0", "vzeroupper\n", base_cfg, true),
    ];

    for (idx, &(name, hit_inst, cfg, expect_slot0)) in ymm8_cases.iter().enumerate() {
        let body = format!(
            "{PLACE_YMM8_SLOT0}{hit_inst}\
             vmovdqu %ymm8,0x00(%rdi)\n\
             vmovdqu %ymm13,0x20(%rdi)"
        );
        let obj = assemble(&body);
        let hit_rip = w.code + ymm8_prefix_len;

        let mut rng = Rng(0x5107_0001 ^ (idx as u64).wrapping_mul(0x9e37_79b9));
        let (init, data) = mk_state(&mut rng, 4);
        let fb0 = pool_exhaust_fallbacks();
        set_force_pool_exhaust_at(hit_rip);
        assert_eq_interp(
            &format!("slot0 alias {name}"),
            &obj,
            &init,
            &data,
            cfg,
            fl::ARITH,
            false,
        );
        set_force_pool_exhaust_at(0);
        assert!(
            pool_exhaust_fallbacks() > fb0,
            "{name}: pool_exhaust_fallbacks did not advance at {hit_rip:#x}"
        );
        let (h0, _) = last_exhaust_slot0();
        if expect_slot0 {
            assert!(
                h0 & (1 << 8) != 0,
                "{name}: expected ymm8 in slot 0 (v18) before exhaustion, got held[0]={h0:#06x}"
            );
        } else {
            assert_eq!(
                h0, 0,
                "{name}: clobbers_low_pool form should evict v18 before inst(), got held[0]={h0:#06x}"
            );
        }
    }

    // 2. defer_acc / nan_acc2 path: clean ymm8 in slot 0, 2-op FP run, force exhaustion on op 2
    //    (inside active defer run where `l.acc == true` and `defer_acc` runs with `nan_acc2`).
    {
        let prefix = format!("{PLACE_YMM8_SLOT0_CLEAN}vaddps %ymm12,%ymm8,%ymm13\n");
        let prefix_len = assemble(&prefix).func("t").len() as u64;
        let body = format!(
            "{prefix}vmulps %ymm12,%ymm8,%ymm14\n\
             vmovdqu %ymm13,0x120(%rdi)\n\
             vmovdqu %ymm14,0x140(%rdi)"
        );
        let obj = assemble(&body);
        let hit_rip = w.code + prefix_len;

        let mut rng = Rng(0x5107_0def);
        let (init, data) = mk_state(&mut rng, 4);
        let fb0 = pool_exhaust_fallbacks();
        set_force_pool_exhaust_at(hit_rip);
        assert_eq_interp(
            "slot0 alias defer_acc_nan_acc2",
            &obj,
            &init,
            &data,
            cfg_defer_acc2,
            fl::ARITH,
            false,
        );
        set_force_pool_exhaust_at(0);
        assert!(
            pool_exhaust_fallbacks() > fb0,
            "defer_acc_nan_acc2: pool_exhaust_fallbacks did not advance"
        );
        let (h0, _) = last_exhaust_slot0();
        assert!(
            h0 & (1 << 8) != 0,
            "defer_acc_nan_acc2: expected ymm8 in slot 0 (v18), got held[0]={h0:#06x}"
        );
    }

    // 3. mmv_get / mmv_put path: mm0 & mm1 share slot 0 (v18); `paddw %mm2,%mm0` hits
    //    mmv(0) -> v18, then `mmv_res(0, Some(v18))` calls `ytmp()` -> returns slot 0 aliasing
    //    mm0 & mm1 before `mmv_put` calls `mm_set`.
    {
        let prefix_len = assemble(PLACE_MM0_SLOT0).func("t").len() as u64;
        let body = format!(
            "{PLACE_MM0_SLOT0}paddw %mm2,%mm0\n\
             movq %mm0,0x00(%rdi)\n\
             movq %mm1,0x08(%rdi)"
        );
        let obj = assemble(&body);
        let hit_rip = w.code + prefix_len;

        let mut rng = Rng(0x5107_000a);
        let (init, data) = mk_state(&mut rng, 0);
        let fb0 = pool_exhaust_fallbacks();
        set_force_pool_exhaust_at(hit_rip);
        assert_eq_interp(
            "slot0 alias mmv_get_put",
            &obj,
            &init,
            &data,
            base_cfg,
            fl::ARITH,
            false,
        );
        set_force_pool_exhaust_at(0);
        assert!(
            pool_exhaust_fallbacks() > fb0,
            "mmv_get_put: pool_exhaust_fallbacks did not advance"
        );
        let (_, m0) = last_exhaust_slot0();
        assert!(
            m0 & (1 << 0) != 0,
            "mmv_get_put: expected mm0 in slot 0 (v18), got mm[0]={m0:#04x}"
        );
    }

    assert_eq!(
        STATEMAP_RETRIES.load(Ordering::Relaxed),
        sm_r0,
        "STATEMAP_RETRIES increased on slot-0 aliasing exhaustion tests"
    );
}
