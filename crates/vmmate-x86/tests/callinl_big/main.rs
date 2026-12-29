//! CALLINL's big leaves under CALLINL's lever sets (callinl_big/common.rs).

mod common;

use vmmate_x86::jit::Config;

/// The lever sets: CALLINL alone, with call continuations, the engine's tier-1 levers (YMM
/// write-back, FLAGS2, STATEMAP) and NZCV-CARRIER beside them.
const LEVERS: &[&str] = &[
    "callinl,callinl_big",
    "call_cont,dispatch2,callinl,callinl_big",
    "every,ic,fault_flags,statemap,flags2,ywb,avxq,callinl,callinl_big",
    "every,ic,fault_flags,statemap,flags2,ywb,flagx,nzcv_carrier,dispatch2,avxq,callinl,callinl_big",
];

/// Each of [`LEVERS`], named by its list.
fn configs() -> Vec<(String, Config)> {
    LEVERS
        .iter()
        .map(|l| {
            let c = Config::default()
                .with_levers(l)
                .unwrap_or_else(|| panic!("unknown lever in {l}"));
            (l.to_string(), c)
        })
        .collect()
}
