//! Dynamic NZCV-CARRIER restore tests (`Config::carrier_dyn_ext`).

mod common;

use vmmate_x86::jit::Config;

fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

fn configs() -> Vec<(String, Config)> {
    vec![
        (
            "nzcv_carrier+ext".to_string(),
            cfg("nzcv_carrier,carrier_dyn_ext"),
        ),
        (
            "shipping_like+ext".to_string(),
            cfg("every,ic,fault_flags,statemap,flags2,nzcv_carrier,carrier_dyn_ext"),
        ),
    ]
}

fn configs32() -> Vec<(String, Config)> {
    vec![
        (
            "i386_nzcv_carrier+ext".to_string(),
            cfg("nzcv_carrier,carrier_dyn_ext"),
        ),
        (
            "i386_shipping_like+ext".to_string(),
            cfg("every,ic,fault_flags,statemap,flags2,nzcv_carrier,carrier_dyn_ext"),
        ),
    ]
}

fn off_config() -> Option<Config> {
    Some(cfg("nzcv_carrier"))
}
