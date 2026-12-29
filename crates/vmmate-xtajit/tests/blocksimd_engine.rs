//! OPT-X64 BLOCKSIMD with the x64 Config the engine runs (`x64_config`,
//! an unset environment: every default-on switch together, NZCV-CARRIER, STATEMAP, FLAGS2, YWB,
//! AVXQ, the MMX levers, LOOPSTEADY and BLOCKSIMD), as process_jit builds it, hardware-TSO
//! fallback included. The kernels, faults and word counts are vmmate-x86's
//! (blocksimd/common.rs).

#[path = "../../vmmate-x86/tests/blocksimd/common.rs"]
mod common;

use vmmate_x86::jit::{BLOCK_SIMD_DEFAULT, Config, Tso};

/// The engine's x64 Config alone.
fn configs() -> Vec<(String, Config)> {
    let mut c = vmmate_xtajit::x64_config();
    if c.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        c.tso = Tso::Rcpc;
    }
    assert_eq!(
        c.max_block_insts_simd, BLOCK_SIMD_DEFAULT,
        "the engine's Config runs BLOCKSIMD: {c:?}"
    );
    vec![("engine".to_string(), c)]
}
