// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-d3d9 --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture <name>
//! d3d9_sm, d3d9_gen and d3d8_decl stop before the DXBC -> MSL translation in the i686 build
//! (see fuzz_bodies/common.rs): that translator runs only in the 64-bit executor. The ignored
//! `fuzz32_d3d9_seeds` writes d3d9_sm and d3d8_decl seeds (assembled shaders) into the corpus.

// sm_common's draw harness (macOS) needs the rig module in scope, as in sm_fuzz.rs
#[cfg(target_os = "macos")]
mod common;
#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;
mod sm_common;

mod fuzz_common {
    include!("fuzz_bodies/common.rs");
}

mod d3d9_sm {
    use super::fuzz_common::{d3d9_run, tokens};
    include!("fuzz_bodies/d3d9_sm.rs");
}

mod d3d9_gen {
    use super::fuzz_common::d3d9_run;
    include!("fuzz_bodies/d3d9_gen.rs");
}

mod d3d8_decl {
    use super::fuzz_common::{d3d9_run, tokens};
    include!("fuzz_bodies/d3d8_decl.rs");
}

mod d3d9_vdecl {
    include!("fuzz_bodies/d3d9_vdecl.rs");
}

mod ddraw_surface {
    include!("fuzz_bodies/ddraw_surface.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_d3d9_sm() {
    driver::run("d3d9_sm", 16384, d3d9_sm::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_d3d9_gen() {
    driver::run("d3d9_gen", 16384, d3d9_gen::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_d3d8_decl() {
    driver::run("d3d8_decl", 16384, d3d8_decl::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_d3d9_vdecl() {
    driver::run("d3d9_vdecl", 4096, d3d9_vdecl::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_ddraw_surface() {
    driver::run("ddraw_surface", 4096, ddraw_surface::run);
}

/// Seeds for d3d9_sm (16 bytes of variant entropy, then the tokens) and d3d8_decl, assembled from
/// shaders of every stage and version, written to <VMMATE_FUZZ32_CORPUS>/<target>.
#[test]
#[ignore = "writes seeds: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_d3d9_seeds() {
    let Some(corpus) = std::env::var_os("VMMATE_FUZZ32_CORPUS").map(std::path::PathBuf::from)
    else {
        return;
    };
    const SHADERS: [&str; 9] = [
        "vs_1_1; dcl_position v0; dcl_color v1; m4x4 oPos, v0, c0; mov a0.x, c8.x
         mov oD0, c[a0.x + 1]; expp oT0, c9.x; logp oT1, c9.y; mov oFog, c9.z",
        "vs_2_0; dcl_position v0; dcl_texcoord v1; defi i0, 3, 0, 1, 0; def c3, 1, 2, 3, 4
         mova a0.x, c1.x; mov r0, c[a0.x + 2]; loop aL, i0; add r0, r0, c[aL]; endloop
         sincos r1.xy, c0.x, c4, c5; sgn r2, c0, r3, r4; lit r3, c0; dst r4, c0, c1
         if b0; mov oT0, r0; else; mov oT0, r1; endif; mov oPos, v0; call l0; ret
         label l0; mov oD0, r2; ret",
        "vs_3_0; dcl_position v0; dcl_texcoord0 v1; dcl_position o0; dcl_texcoord0 o1
         dcl_texcoord1 o2.xy; dcl_texcoord2 o2.zw; dcl_2d s0; defi i0, 2, 0, 1, 0
         mov o0, v0; texldl r0, v1, s0; loop aL, i0; mov o[aL + 1], r0; endloop
         setp_gt p0, c0, c1; (p0) mov o1, c2; crs r1.xyz, c0, c1; nrm r2, r1",
        "ps_1_1; tex t0; tex t1; mul r0, t0, v0; mad r0, t1, c0, r0",
        "ps_1_3; tex t0; texm3x2pad t1, t0; texm3x2tex t2, t0; add r0, t2, v0",
        "ps_1_4; texld r0, t0; texcrd r1.rgb, t1; mul r0, r0, c0; phase; texld r2, r0; add r0, r0, r2",
        "ps_2_0; dcl t0; dcl_2d s0; def c1, 0.5, 0.5, 0.5, 1; texld r0, t0, s0; mul r0, r0, c1
         mov oC0, r0",
        "ps_3_0; dcl_texcoord0 v0; dcl_2d s0; defb b0, true; if b0; texld r0, v0, s0; else
         mov r0, c0; endif; dsx r1, v0; dsy r2, v0; texldd r3, v0, s0, r1, r2; mov oC0, r0",
        "vs_1_1; m4x4 oPos, v0, c0; mov oD0, v5; mov oT0, v7",
    ];
    let words = |t: &[u32]| -> Vec<u8> { t.iter().flat_map(|w| w.to_le_bytes()).collect() };
    let write = |target: &str, n: usize, b: &[u8]| {
        let dir = corpus.join(target);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("asm-{n:03}")), b).unwrap();
    };
    // D3D8 declaration: stream 0, position (float3) in v0, colour (D3DCOLOR) in v5, texcoord
    // (float2) in v7, one constant at c4, end
    let decl: [u32; 10] = [
        0x2000_0000,
        0x4002_0000,
        0x4004_0005,
        0x4001_0007,
        0x8200_0004,
        0,
        0,
        0,
        0,
        0xffff_ffff,
    ];
    for (n, src) in SHADERS.iter().enumerate() {
        let t = sm_common::asm(src);
        let mut b = vec![0u8; 16];
        b.extend(words(&t));
        write("d3d9_sm", n, &b);
        let mut b = vec![decl.len() as u8];
        b.extend([0u8; 16]);
        b.extend(words(&decl));
        b.extend(words(&t));
        write("d3d8_decl", n, &b);
    }
}
