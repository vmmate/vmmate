//! VRA `maddubs_keep` regression test:
//! 1. Compares `Config::vra = true` against `Config::vra = false` on three AVX2 `vpmaddubsw`
//!    pixel kernels (`tests/common/avx2_pixel.rs`) under two configs:
//!    - `simd_baseline_cfg` (`simd_engine_cfg` with `maddubs_keep_wide = false`): every kernel
//!      must have `hits_off > 0` and `hits_on >= hits_off`.
//!    - `simd_engine_cfg` (shipping x64 engine defaults, `maddubs_keep_wide = true`): every kernel
//!      must have `hits_off > 0` and strictly fewer hot words before `Out::fin` (`hot_on < hot_off`);
//!      `had8x4` and `filter6` must keep `hits_on >= hits_off`, while `had4wide` has a tripwire
//!      `hits_on + 1 >= hits_off` (14-register VRA pressure: 8+ protected dirty YMMs + 1 pinned +
//!      5 `MbRegs` under `maddubs_keep_wide` forces at most one hint eviction).
//! 2. Verifies bit-for-bit interpreter equivalence (`Mode::Interp` vs `Mode::Jit`, both `vra=false`
//!    and `vra=true`, with `set_statemap_check(Some(true))`) on randomized state for all three
//!    kernels plus a synthetic high-dirty (10 dirty YMM uppers) adjacent `vpmaddubsw` sequence.

#[path = "difforacle/allon.rs"]
mod allon;
#[path = "common/avx2_pixel.rs"]
mod avx2_pixel;

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{
    BLOCK_SIMD_DEFAULT, Config, MADDKEEP_HITS, Tso, YWB_RETRIES, block_words_fin, fault,
    set_statemap_check,
};
use vmmate_x86::state::reg;
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

fn simd_engine_cfg(vra: bool) -> Config {
    let mut c = allon::config();
    c.nzcv_carrier = false;
    c.carrier_rec = false;
    c.exact_nan = false;
    c.unit_cap = 0;
    c.max_block_insts_simd = BLOCK_SIMD_DEFAULT;
    c.tso = Tso::Hardware;
    c.vra = vra;
    c
}

fn simd_baseline_cfg(vra: bool) -> Config {
    let mut c = simd_engine_cfg(vra);
    c.maddubs_keep_wide = false;
    c
}

fn translate_counts(bytes: &[u8], cfg: Config) -> (usize, usize, u64) {
    let w = testkit::window();
    // SAFETY: testkit::window is mapped RW for the process lifetime; caller holds testkit::lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), w.code as *mut u8, bytes.len());
    }
    let h0 = MADDKEEP_HITS.load(Relaxed);
    let (code, hot) = block_words_fin(cfg, w.code).expect("block_words_fin");
    let hits = MADDKEEP_HITS.load(Relaxed) - h0;
    (hot, code.len(), hits)
}

#[test]
fn vra_maddkeep_hits_and_hot_words() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let had8x4 = avx2_pixel::assemble(avx2_pixel::HAD8X4);
    let had4wide = avx2_pixel::assemble(avx2_pixel::HAD4WIDE);
    let filter6 = avx2_pixel::assemble(avx2_pixel::FILTER6);

    let kernels: &[(&str, &[u8])] = &[
        ("had8x4", &had8x4.text),
        ("had4wide", &had4wide.text),
        ("filter6", &filter6.text),
    ];

    let r0 = YWB_RETRIES.load(Relaxed);
    let mut failures = Vec::new();

    for &(name, bytes) in kernels {
        let (hot_off_base, tot_off_base, hits_off_base) =
            translate_counts(bytes, simd_baseline_cfg(false));
        let (hot_on_base, tot_on_base, hits_on_base) =
            translate_counts(bytes, simd_baseline_cfg(true));
        let (hot_off, tot_off, hits_off) = translate_counts(bytes, simd_engine_cfg(false));
        let (hot_on, tot_on, hits_on) = translate_counts(bytes, simd_engine_cfg(true));
        println!(
            "{name:<22} [base]   | off: hot={hot_off_base:>3} tot={tot_off_base:>3} hits={hits_off_base:>2} | \
             on: hot={hot_on_base:>3} tot={tot_on_base:>3} hits={hits_on_base:>2} | \
             d_hot={:+} d_hits={:+}",
            hot_on_base as isize - hot_off_base as isize,
            hits_on_base as i64 - hits_off_base as i64,
        );
        println!(
            "{name:<22} [engine] | off: hot={hot_off:>3} tot={tot_off:>3} hits={hits_off:>2} | \
             on: hot={hot_on:>3} tot={tot_on:>3} hits={hits_on:>2} | \
             d_hot={:+} d_hits={:+}",
            hot_on as isize - hot_off as isize,
            hits_on as i64 - hits_off as i64,
        );
        if hits_off_base == 0 {
            failures.push(format!(
                "{name} [base]: expected maddubs_keep hits > 0 with VRA off"
            ));
        }
        if hits_on_base < hits_off_base {
            failures.push(format!(
                "{name} [base]: VRA-on lost maddubs_keep hits ({hits_on_base} < {hits_off_base})"
            ));
        }
        if hits_off == 0 {
            failures.push(format!(
                "{name} [engine]: expected maddubs_keep hits > 0 with VRA off"
            ));
        }
        if name.contains("had4wide") {
            if hits_on + 1 < hits_off {
                failures.push(format!(
                    "{name} [engine]: VRA-on lost more than 1 maddubs_keep hit ({hits_on} + 1 < {hits_off}; \
                     expected at most 1 hint eviction from 14-register pressure: \
                     8 protected dirty YMMs + 1 pinned + 5 MbRegs under maddubs_keep_wide)"
                ));
            }
        } else if hits_on < hits_off {
            failures.push(format!(
                "{name} [engine]: VRA-on lost maddubs_keep hits ({hits_on} < {hits_off})"
            ));
        }
        if hot_on >= hot_off {
            failures.push(format!(
                "{name} [engine]: expected strictly fewer hot words with VRA on ({hot_on} >= {hot_off})"
            ));
        }
    }

    assert_eq!(
        YWB_RETRIES.load(Relaxed),
        r0,
        "YWB_RETRIES must stay 0 across AVX2 vpmaddubsw kernels"
    );
    assert!(
        failures.is_empty(),
        "VRA maddubs_keep regression:\n  {}",
        failures.join("\n  ")
    );
}

struct StatemapCheckGuard;
impl Drop for StatemapCheckGuard {
    fn drop(&mut self) {
        set_statemap_check(None);
    }
}

fn run_raw(
    code: &[u8],
    stop_rip: u64,
    data: &[u8],
    init: &CpuState,
    mode: Mode,
    cfg: Config,
) -> (CpuState, Exit, Vec<u8>) {
    let w = testkit::window();
    // SAFETY: testkit::window is mapped RW for the process lifetime; caller holds testkit::lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut c = init.clone();
    c.rip = w.code;
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(stop_rip);
    // SAFETY: fixture pointers are initialized strictly inside `w.data`.
    let exit = unsafe { emu.run(&mut c) };
    let mut out = vec![0u8; data.len()];
    // SAFETY: as above.
    unsafe {
        std::ptr::copy_nonoverlapping(w.data as *const u8, out.as_mut_ptr(), data.len());
    }
    (c, exit, out)
}

fn assert_interp_equiv(label: &str, code: &[u8], stop_rip: u64, data: &[u8], init: &CpuState) {
    let (ic, ie, id) = run_raw(code, stop_rip, data, init, Mode::Interp, Config::default());
    assert_eq!(
        ie,
        Exit::Boundary(stop_rip),
        "{label}: interp did not reach stop_rip ({ie:?})"
    );
    for vra in [false, true] {
        let (jc, je, jd) = run_raw(code, stop_rip, data, init, Mode::Jit, simd_engine_cfg(vra));
        let tag = format!("{label} (vra={vra})");
        assert_eq!(je, ie, "{tag}: exit mismatch");
        assert_eq!(jc.rip, ic.rip, "{tag}: rip mismatch");
        assert_eq!(jc.gpr, ic.gpr, "{tag}: gpr mismatch");
        assert_eq!(jc.xmm, ic.xmm, "{tag}: xmm mismatch");
        assert_eq!(jc.ymmh, ic.ymmh, "{tag}: ymmh mismatch");
        assert_eq!(jc.rflags(), ic.rflags(), "{tag}: rflags mismatch");
        assert_eq!(jd, id, "{tag}: memory mismatch");
    }
}

fn random_state_and_data(rng: &mut Rng) -> (CpuState, Vec<u8>) {
    let mut data = vec![0u8; 4096];
    for chunk in data.as_chunks_mut::<8>().0 {
        *chunk = rng.u64().to_le_bytes();
    }
    let mut c = CpuState::default();
    for g in &mut c.gpr {
        *g = rng.u64();
    }
    for k in 0..16 {
        c.xmm[k] = [rng.u64(), rng.u64()];
        c.ymmh[k] = [rng.u64(), rng.u64()];
    }
    (c, data)
}

#[test]
fn vra_maddkeep_interp_equivalence() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    set_statemap_check(Some(true));
    let _guard = StatemapCheckGuard;

    let w = testkit::window();
    let stop_ret = w.code + 0x1000;
    let mut rng = Rng(0x5652_414d_4144_444b);

    let had8x4 = avx2_pixel::assemble(avx2_pixel::HAD8X4);
    let had4wide_obj = avx2_pixel::assemble(avx2_pixel::HAD4WIDE);
    let filter6_obj = avx2_pixel::assemble(avx2_pixel::FILTER6);

    // 1. had8x4 (unmodified, no RIP-rel loads, ends in `ret`)
    for seed in 0..3 {
        let (mut c, mut data) = random_state_and_data(&mut rng);
        c.gpr[reg::RCX] = w.data + 0x100;
        c.gpr[reg::RDX] = 32;
        c.gpr[reg::R10] = 96;
        c.gpr[reg::R8] = w.data + 0x400;
        c.gpr[reg::R9] = 32;
        c.gpr[reg::R11] = 96;
        c.gpr[reg::RSP] = w.data + 0x800;
        data[0x800..0x808].copy_from_slice(&stop_ret.to_le_bytes());
        assert_interp_equiv(
            &format!("had8x4 seed {seed}"),
            &had8x4.text,
            stop_ret,
            &data,
            &c,
        );
    }

    // 2. had4wide (3 RIP-rel loads redirected to 32B-aligned `w.data` slots, ends in `ret`)
    let mut had4wide = had4wide_obj.text.clone();
    avx2_pixel::patch_rip_rel(&mut had4wide, &had4wide_obj, "rip_mul_end", w.code, w.data);
    avx2_pixel::patch_rip_rel(
        &mut had4wide,
        &had4wide_obj,
        "rip_mask1_end",
        w.code,
        w.data + 0x20,
    );
    avx2_pixel::patch_rip_rel(
        &mut had4wide,
        &had4wide_obj,
        "rip_mask2_end",
        w.code,
        w.data + 0x40,
    );
    for seed in 0..3 {
        let (mut c, mut data) = random_state_and_data(&mut rng);
        c.gpr[reg::RCX] = w.data + 0x100;
        c.gpr[reg::RDX] = 32;
        c.gpr[reg::R8] = 96;
        // rsp + 0x28 and rsp + 0x48 must be 32B-aligned for `vmovdqa [rsp + 0x28/0x48], ymm`.
        c.gpr[reg::RSP] = w.data + 0x818;
        data[0x818..0x820].copy_from_slice(&stop_ret.to_le_bytes());
        assert_interp_equiv(
            &format!("had4wide seed {seed}"),
            &had4wide,
            stop_ret,
            &data,
            &c,
        );
    }

    // 3. filter6 (1 RIP-rel load redirected to `w.data + 0x60`, 2 loop iterations)
    let mut filter6 = filter6_obj.text.clone();
    avx2_pixel::patch_rip_rel(
        &mut filter6,
        &filter6_obj,
        "rip_shuf_end",
        w.code,
        w.data + 0x60,
    );
    let stop_filter6 = w.code + filter6.len() as u64;
    for seed in 0..3 {
        let (mut c, data) = random_state_and_data(&mut rng);
        c.gpr[reg::R8] = 0x40;
        c.gpr[reg::R9] = w.data + 0x100;
        c.gpr[reg::RDX] = w.data + 0x300;
        c.gpr[reg::RSI] = w.data + 0x600;
        c.gpr[reg::R11] = w.data + 0x700;
        c.gpr[reg::RCX] = w.data + 0x800;
        c.gpr[reg::R10] = (-0x40i64) as u64;
        assert_interp_equiv(
            &format!("filter6 seed {seed}"),
            &filter6,
            stop_filter6,
            &data,
            &c,
        );
    }

    // 4. Synthetic high-dirty kernel (10 dirty YMM uppers -> clean=4 when entering MbKeep,
    // exercising the dirty-spill path in `lanes3_vra` when `unbusy >= 8 && clean >= 3`).
    let synth = testkit::assemble(
        ".globl _t\n_t:\n\
         vpaddb %ymm15, %ymm0, %ymm0\n\
         vpaddb %ymm15, %ymm1, %ymm1\n\
         vpaddb %ymm15, %ymm2, %ymm2\n\
         vpaddb %ymm15, %ymm3, %ymm3\n\
         vpaddb %ymm15, %ymm4, %ymm4\n\
         vpaddb %ymm15, %ymm5, %ymm5\n\
         vpaddb %ymm15, %ymm6, %ymm6\n\
         vpaddb %ymm15, %ymm7, %ymm7\n\
         vpaddb %ymm15, %ymm8, %ymm8\n\
         vpaddb %ymm15, %ymm9, %ymm9\n\
         vpmaddubsw %ymm10, %ymm0, %ymm11\n\
         vpmaddubsw %ymm10, %ymm1, %ymm12\n\
         vpmaddubsw %ymm10, %ymm2, %ymm13\n\
         vpmaddubsw %ymm10, %ymm3, %ymm14\n\
         vpaddw %ymm11, %ymm4, %ymm4\n\
         vpaddw %ymm12, %ymm5, %ymm5\n\
         vpaddw %ymm13, %ymm6, %ymm6\n\
         vpaddw %ymm14, %ymm7, %ymm7\n\
         .globl _end\n_end:\n",
    )
    .expect("assemble synthetic high-dirty kernel");
    let synth_code = synth.func("t");
    let stop_synth = w.code + (synth.sym("end") - synth.sym("t")) as u64;
    for seed in 0..3 {
        let (c, data) = random_state_and_data(&mut rng);
        assert_interp_equiv(
            &format!("synth_10dirty seed {seed}"),
            synth_code,
            stop_synth,
            &data,
            &c,
        );
    }
}
