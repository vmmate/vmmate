// vmmate-media (GPL-3.0-or-later, see crates/vmmate-media)
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-media --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture <name>

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod decodebin {
    include!("fuzz_bodies/decodebin.rs");
}

mod mpeg2dec {
    include!("fuzz_bodies/mpeg2dec.rs");
}

mod vp8dec {
    include!("fuzz_bodies/vp8dec.rs");
}

mod color {
    include!("fuzz_bodies/color.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_decodebin() {
    // SAFETY: before driver::run starts its watchdog; run it with --exact (the doc's command), so
    // no other test thread reads the environment meanwhile (on Windows, the only target this
    // runs on, set_var is SetEnvironmentVariableW, which is thread-safe anyway)
    unsafe { std::env::set_var("VMMATE_MEDIA_GAPS", "1") };
    driver::run("decodebin", 65536, decodebin::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_mpeg2dec() {
    driver::run("mpeg2dec", 65536, mpeg2dec::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_vp8dec() {
    driver::run("vp8dec", 65536, vp8dec::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_color() {
    driver::run("color", 4096, color::run);
}
