// SPDX-License-Identifier: GPL-3.0-or-later
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-mci --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture <name>

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod cue {
    include!("fuzz_bodies/cue.rs");
}

mod msf {
    include!("fuzz_bodies/msf.rs");
}

mod ogg {
    include!("fuzz_bodies/ogg.rs");
}

mod wav {
    include!("fuzz_bodies/wav.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_cue() {
    driver::run("cue", 16384, cue::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_msf() {
    driver::run("msf", 4096, msf::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_ogg() {
    driver::run("ogg", 65536, ogg::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_wav() {
    driver::run("wav", 8192, wav::run);
}
