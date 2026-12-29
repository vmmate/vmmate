//! OPT-X64 BLOCKSIMD under its lever sets (blocksimd/common.rs).

mod common;

use vmmate_x86::jit::{AVXQ_ALL, Config, Tso};

/// The lever alone, with AVXQ and YWB, and with the engine's tier-1 levers beside them; each
/// with Config::fault_flags, under which RFLAGS at a fault are exact.
fn configs() -> Vec<(String, Config)> {
    let simd = |levers: &str, avxq: u8| {
        let c = Config::default()
            .with_levers(levers)
            .unwrap_or_else(|| panic!("unknown lever in {levers}"));
        (
            levers.to_string(),
            Config {
                avxq,
                tso: Tso::Rcpc,
                ..c
            },
        )
    };
    vec![
        simd("fault_flags,blocksimd", 0),
        simd("fault_flags,blocksimd,statemap,ywb", AVXQ_ALL),
        simd(
            "every,ic,fault_flags,dispatch2,statemap,flags2,flagx,ywb,nzcv_carrier,blocksimd",
            AVXQ_ALL,
        ),
    ]
}
