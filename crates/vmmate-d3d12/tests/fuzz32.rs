//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=300 \
//!     cargo test -p vmmate-d3d12 --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture fuzz32_psolib

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod psolib {
    include!("fuzz_bodies/psolib.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_psolib() {
    driver::run("psolib", 1 << 16, psolib::run);
}
