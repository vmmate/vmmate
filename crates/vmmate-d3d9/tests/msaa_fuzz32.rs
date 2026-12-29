//! vmmate-d3d9's multisampling-rules fuzz body (tests/msaa_fuzz/body.rs, the same code the
//! cargo-fuzz target fuzz-msaa runs) under the wine-hosted mutation driver
//! (tests/fuzz32/driver.rs at the repository root), for the i686 build under wine32, where
//! libFuzzer has no runtime. Ignored: it runs only when asked, with a corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-d3d9 --test msaa_fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture fuzz32_msaa_rules

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod msaa_rules {
    include!("msaa_fuzz/body.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_msaa_rules() {
    driver::run("msaa_rules", 256, msaa_rules::run);
}

/// The body over a fixed set of inputs (every run, every target).
#[test]
fn msaa_rules_seeds() {
    for seed in 0u32..4096 {
        let mut d = Vec::with_capacity(52);
        for i in 0..13u32 {
            d.extend_from_slice(
                &(seed.wrapping_mul(0x9e37_79b9) ^ i.wrapping_mul(0x85eb_ca6b) ^ seed << i)
                    .to_le_bytes(),
            );
        }
        msaa_rules::run(&d);
        d[0..4].copy_from_slice(&seed.to_le_bytes());
        msaa_rules::run(&d);
    }
}
