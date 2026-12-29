// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-d2dgeom --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture <name>
//! The libFuzzer target runs it under AddressSanitizer; this driver has no sanitizer, so only
//! panics (the body's asserts, bounds and overflow checks) and hard crashes show here.

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod d2dgeom_abi {
    include!("fuzz_bodies/d2dgeom_abi.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_d2dgeom_abi() {
    driver::run("d2dgeom_abi", 4096, d2dgeom_abi::run);
}
