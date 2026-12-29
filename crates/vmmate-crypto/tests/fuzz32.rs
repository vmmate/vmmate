// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-crypto --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture <name>

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod crypto_verify {
    include!("fuzz_bodies/crypto_verify.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_crypto_verify() {
    driver::run("crypto_verify", 4096, crypto_verify::run);
}
