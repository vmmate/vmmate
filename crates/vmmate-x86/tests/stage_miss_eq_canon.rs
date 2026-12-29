//! T1: blocks staged with the canonical Config are the blocks a compile with the canonical Config makes, word for word. Its own test binary: the persistent cache keys one
//! Config per process, and tier 2 needs guest faults installed.

#[path = "xt1/common.rs"]
mod common;
#[path = "stage_eq/eq.rs"]
mod eq;

use common::*;
use eq::*;
use vmmate_x86::jit::{Config, fault, stage};

#[test]
fn canonical_staged_code_is_canonical_compiled_code() {
    let _s = serial();
    setup("1");
    fault::install_guest_faults();
    fresh(false, false);
    let live = Config {
        statemap: true,
        flags2: true,
        ywb: true,
        ..t1_config()
    };
    let canon = Config {
        statemap: false,
        flags2: false,
        ywb: false,
        unit_cap: 0,
        ..live
    };
    staged_code_is_compiled_code(stage::CANON, live, canon);
}
