// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-dxbc --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture <name>

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod common {
    include!("fuzz_bodies/common.rs");
}

mod dxbc_container {
    use super::common::fix_dxbc;
    include!("fuzz_bodies/dxbc_container.rs");
}

mod dxbc_decode {
    include!("fuzz_bodies/dxbc_decode.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_dxbc_container() {
    driver::run("dxbc_container", 65536, dxbc_container::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_dxbc_decode() {
    driver::run("dxbc_decode", 65536, dxbc_decode::run);
}
