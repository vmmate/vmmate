//! OPT-X64 CARRIER_EDGE_TRIM with the real engine configs (`x64_config` and
//! `i386_config`, an unset environment: NZCV-CARRIER + CARRIER_EDGE_TRIM + STATEMAP + FLAGS2 +
//! YWB + CALLINL + LOOPSTEADY + MMX levers), hardware-TSO fallback included.
//! The tests live in `vmmate-x86/tests/carrier_edge_trim/common.rs`.

#[path = "../../vmmate-x86/tests/carrier_edge_trim/common.rs"]
mod common;

use vmmate_x86::jit::{Config, Tso};

fn configs() -> Vec<(String, Config)> {
    let mut c = vmmate_xtajit::x64_config();
    if c.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        c.tso = Tso::Rcpc;
    }
    // x64 runs without the carrier unless VMMATE_X86_NZCV_CARRIER is set (Z2): these
    // tests pin the carrier-on engine path that setting selects, with every other engine default.
    if std::env::var_os("VMMATE_X86_NZCV_CARRIER").is_none() {
        assert!(!c.nzcv_carrier, "unset x64: carrier off by default");
        c.nzcv_carrier = true;
    }
    let env_off = std::env::var("VMMATE_X86_CARRIER_EDGE_TRIM").as_deref() == Ok("0");
    assert!(
        c.nzcv_carrier && (env_off || c.carrier_edge_trim),
        "engine x64_config must enable nzcv_carrier and carrier_edge_trim by default: {c:?}"
    );
    vec![("engine_x64".to_string(), c)]
}

fn configs32() -> Vec<(String, Config)> {
    let c32 = vmmate_xtajit::i386_config();
    let env_off = std::env::var("VMMATE_X86_CARRIER_EDGE_TRIM").as_deref() == Ok("0");
    assert!(
        c32.nzcv_carrier && (env_off || c32.carrier_edge_trim),
        "engine i386_config must enable nzcv_carrier and carrier_edge_trim by default: {c32:?}"
    );
    vec![("engine_i386".to_string(), c32)]
}
