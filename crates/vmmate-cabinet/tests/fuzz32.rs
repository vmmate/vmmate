// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus (fuzz/gen-seeds.py), e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/home/user/fz VMMATE_FUZZ32_SECS=300 \
//!     cargo test -p vmmate-cabinet --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture fuzz32_lzx

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod frames {
    include!("fuzz_bodies/frames.rs");
}

mod lzx {
    include!("fuzz_bodies/lzx.rs");
}

mod mszip {
    include!("fuzz_bodies/mszip.rs");
}

mod qtm {
    include!("fuzz_bodies/qtm.rs");
}

mod fdi {
    include!("fuzz_bodies/fdi.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_lzx() {
    driver::run("lzx", 200_000, lzx::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_mszip() {
    driver::run("mszip", 200_000, mszip::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_qtm() {
    driver::run("qtm", 200_000, qtm::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_fdi() {
    driver::run("fdi", 200_000, fdi::run);
}
