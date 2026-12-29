//! OPT-X64 Item 2 (`Config::carrier_edge_trim`) tests.

mod common;

use vmmate_x86::jit::Config;

fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

fn configs() -> Vec<(String, Config)> {
    vec![(
        "shipping_like".to_string(),
        cfg(
            "every,ic,fault_flags,callinl,avxq,ycache_loop,call_cont,statemap,flags2,ywb,mmx_lazy,mmxv,mmxwb,mmxwarm,mmxr,zeroidiom,nzcv_carrier,carrier_dyn_ext,carrier_edge_trim",
        ),
    )]
}

fn configs32() -> Vec<(String, Config)> {
    vec![(
        "i386_shipping_like".to_string(),
        cfg(
            "every,ic,fault_flags,callinl,avxq,ycache_loop,call_cont,statemap,flags2,ywb,mmx_lazy,mmxv,mmxwb,mmxwarm,mmxr,zeroidiom,nzcv_carrier,carrier_dyn_ext,carrier_edge_trim",
        ),
    )]
}
