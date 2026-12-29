//! OPT-X64 S1 Slice 3 offline YMMH-op counter (plan-v2 §4.1 item 3 decision point).
//!
//! Translates five representative x86-64 AVX2 pixel-processing kernels (`sad4`, `had4wide`,
//! `sad3`, `filter6`, `chroma2` from `tests/common/avx2_pixel.rs`) under the x64 shipping
//! config with `vra = false` vs `vra = true`, and prints per-kernel:
//! - `LDR Q` and `STR Q` to `[x28, #688..944)` (`CpuState::ymmh`)
//! - `LDP Q` and `STP Q` to `[x28, #688..944)`
//! - total YMMH memory ops (`ldr + str + ldp + stp`)
//! - total emitted AArch64 words
//! - `VRA_SPILLS`, `VRA_INPLACE`, `VRA_LOW_EVICTS`
//! - 128-bit STLF hazards (`STR Q` -> `LDR Q` to the same `[x28 + off]` within 12 words)
//! - `v18..v23` register usage histogram
//!
//! Run with:
//! `cargo test -p vmmate-x86 --test vra_count -- --ignored --nocapture`

#[path = "difforacle/allon.rs"]
mod allon;
#[path = "common/avx2_pixel.rs"]
mod avx2_pixel;

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{
    BLOCK_SIMD_DEFAULT, Config, Tso, VRA_INPLACE, VRA_LOW_EVICTS, VRA_SPILLS, YWB_RETRIES,
    block_words,
};
use vmmate_x86::state::off;
use vmmate_x86::testkit;

#[derive(Default)]
struct Metrics {
    words: usize,
    ldr_q: usize,
    str_q: usize,
    ldp_q: usize,
    stp_q: usize,
    stlf: usize,
    spills: u64,
    inplace: u64,
    low_evicts: u64,
    low_hist: [usize; 6], // v18..=v23
}

fn decode_ymmh(words: &[u32]) -> Metrics {
    const YMMH_LO: i32 = off::YMMH as i32;
    const YMMH_HI: i32 = YMMH_LO + 256;
    assert_eq!(YMMH_LO, 688);

    let mut m = Metrics {
        words: words.len(),
        ..Metrics::default()
    };
    let mut last_store: [Option<usize>; 16] = [None; 16];

    for (idx, &w) in words.iter().enumerate() {
        let rn = (w >> 5) & 31;
        let rt = (w & 31) as usize;
        let rt2 = ((w >> 10) & 31) as usize;

        // LDR Q / STR Q unsigned offset (a64.rs:1206-1220)
        if (w & 0xffc0_0000) == 0x3dc0_0000 && rn == 28 {
            let off_b = (((w >> 10) & 0xfff) * 16) as i32;
            if (YMMH_LO..YMMH_HI).contains(&off_b) {
                m.ldr_q += 1;
                let slot = ((off_b - YMMH_LO) / 16) as usize;
                if let Some(st_idx) = last_store[slot]
                    && idx.saturating_sub(st_idx) <= 12
                {
                    m.stlf += 1;
                }
            }
            if (18..=23).contains(&rt) {
                m.low_hist[rt - 18] += 1;
            }
        } else if (w & 0xffc0_0000) == 0x3d80_0000 && rn == 28 {
            let off_b = (((w >> 10) & 0xfff) * 16) as i32;
            if (YMMH_LO..YMMH_HI).contains(&off_b) {
                m.str_q += 1;
                let slot = ((off_b - YMMH_LO) / 16) as usize;
                last_store[slot] = Some(idx);
            }
            if (18..=23).contains(&rt) {
                m.low_hist[rt - 18] += 1;
            }
        } else if (w & 0xffc0_0000) == 0xad40_0000 && rn == 28 {
            // LDP Q (a64.rs:1242)
            let imm7 = (((w >> 15) & 0x7f) as i32) << 25 >> 25;
            let off_b = imm7 * 16;
            if (YMMH_LO..YMMH_HI).contains(&off_b) {
                m.ldp_q += 1;
                let s0 = ((off_b - YMMH_LO) / 16) as usize;
                for s in [s0, s0 + 1] {
                    if s < 16
                        && let Some(st_idx) = last_store[s]
                        && idx.saturating_sub(st_idx) <= 12
                    {
                        m.stlf += 1;
                    }
                }
            }
            if (18..=23).contains(&rt) {
                m.low_hist[rt - 18] += 1;
            }
            if (18..=23).contains(&rt2) {
                m.low_hist[rt2 - 18] += 1;
            }
        } else if (w & 0xffc0_0000) == 0xad00_0000 && rn == 28 {
            // STP Q (a64.rs:1239)
            let imm7 = (((w >> 15) & 0x7f) as i32) << 25 >> 25;
            let off_b = imm7 * 16;
            if (YMMH_LO..YMMH_HI).contains(&off_b) {
                m.stp_q += 1;
                let s0 = ((off_b - YMMH_LO) / 16) as usize;
                if s0 < 16 {
                    last_store[s0] = Some(idx);
                }
                if s0 + 1 < 16 {
                    last_store[s0 + 1] = Some(idx);
                }
            }
            if (18..=23).contains(&rt) {
                m.low_hist[rt - 18] += 1;
            }
            if (18..=23).contains(&rt2) {
                m.low_hist[rt2 - 18] += 1;
            }
        } else if (w & 0x1f00_0000) == 0x0e00_0000
            || (w & 0x1f00_0000) == 0x0f00_0000
            || (w & 0x3e00_0000) == 0x3c00_0000
        {
            // AdvSIMD data processing / non-ST vector load-store destination Rd
            if (18..=23).contains(&rt) {
                m.low_hist[rt - 18] += 1;
            }
        }
    }
    m
}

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

#[test]
#[ignore = "offline S1 slice-3 decision-point counter; run with -- --ignored --nocapture"]
fn vra_pixel_kernel_ymmh_counter() {
    let _g = testkit::lock();
    let w = testkit::window();

    let sad4 = avx2_pixel::assemble(avx2_pixel::SAD4);
    let had4wide = avx2_pixel::assemble(avx2_pixel::HAD4WIDE);
    let sad3 = avx2_pixel::assemble(avx2_pixel::SAD3);
    let filter6 = avx2_pixel::assemble(avx2_pixel::FILTER6);
    let chroma2 = avx2_pixel::assemble(avx2_pixel::CHROMA2);

    let kernels: &[(&str, &[u8])] = &[
        ("sad4", &sad4.text),
        ("had4wide", &had4wide.text),
        ("sad3", &sad3.text),
        ("filter6", &filter6.text),
        ("chroma2", &chroma2.text),
    ];

    println!();
    println!(
        "{:<24} | {:<4} | {:>5} | {:>5} | {:>5} | {:>5} | {:>5} | {:>5} | {:>6} | {:>5} | {:>4} | v18..v23",
        "Kernel",
        "VRA",
        "Words",
        "LDR_Q",
        "STR_Q",
        "LDP_Q",
        "STP_Q",
        "TotOp",
        "Spills",
        "Inpl",
        "STLF"
    );
    println!("{}", "-".repeat(120));

    let r0 = YWB_RETRIES.load(Relaxed);
    for &(name, bytes) in kernels {
        // SAFETY: testkit::window is mapped RW for the process lifetime; caller holds testkit::lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), w.code as *mut u8, bytes.len());
        }
        for vra in [false, true] {
            let cfg = simd_engine_cfg(vra);
            let s0 = VRA_SPILLS.load(Relaxed);
            let i0 = VRA_INPLACE.load(Relaxed);
            let e0 = VRA_LOW_EVICTS.load(Relaxed);
            let words = block_words(cfg, w.code)
                .unwrap_or_else(|| panic!("block_words failed for {name} (vra={vra})"));
            let mut m = decode_ymmh(&words);
            m.spills = VRA_SPILLS.load(Relaxed) - s0;
            m.inplace = VRA_INPLACE.load(Relaxed) - i0;
            m.low_evicts = VRA_LOW_EVICTS.load(Relaxed) - e0;
            let tot = m.ldr_q + m.str_q + m.ldp_q + m.stp_q;
            println!(
                "{:<24} | {:<4} | {:>5} | {:>5} | {:>5} | {:>5} | {:>5} | {:>5} | {:>6} | {:>5} | {:>4} | {:?} (low_ev={})",
                name,
                if vra { "on" } else { "off" },
                m.words,
                m.ldr_q,
                m.str_q,
                m.ldp_q,
                m.stp_q,
                tot,
                m.spills,
                m.inplace,
                m.stlf,
                m.low_hist,
                m.low_evicts,
            );
        }
    }
    assert_eq!(
        YWB_RETRIES.load(Relaxed),
        r0,
        "YWB_RETRIES must stay 0 across all 5 AVX2 pixel kernels"
    );
}
