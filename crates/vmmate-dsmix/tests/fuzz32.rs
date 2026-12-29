// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsmix/LICENSE)
//! The crate's fuzz entry point (tests/fuzz_bodies/fx.rs, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686 build
//! under wine32, where libFuzzer has no runtime. Ignored: it runs only when asked, with a corpus:
//!   VMMATE_FUZZ32_CORPUS=Z:/path/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-dsmix --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture fuzz32_fx

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod fx {
    include!("fuzz_bodies/fx.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_fx() {
    driver::run("fx", 256, fx::run);
}
