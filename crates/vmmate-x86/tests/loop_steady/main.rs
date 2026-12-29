//! OPT-X64 LOOPSTEADY under FLAGS2's lever sets (loop_steady/common.rs).

mod common;

use vmmate_x86::jit::Config;

/// Each of [`common::LEVERS`], named by its list.
fn configs() -> Vec<(String, Config)> {
    common::LEVERS
        .iter()
        .map(|l| (l.to_string(), common::cfg(l)))
        .collect()
}
