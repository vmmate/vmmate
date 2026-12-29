// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
//! The fuzz bodies (tests/fuzz_bodies, the code cargo-fuzz runs) under the deterministic mutation
//! driver (tests/fuzz32/driver.rs at the repository root), for the shipped arch: halftone's NEON
//! path (src/halftone.rs, taken only on aarch64) and the row loops LLVM vectorises for aarch64 are
//! never reached by the x86_64 libFuzzer runs. On Linux the bodies run under
//! qemu-aarch64-static (python3 -I scripts/a64-tests.py --fuzz 600), on the Mac natively. The
//! halftone body compares the fast path with the reference port byte for byte, so on aarch64 it
//! checks NEON against scalar. Ignored: they run only when asked, with the seeds as corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=crates/vmmate-gdi/fuzz/seeds VMMATE_FUZZ32_OUT=/tmp/a64 VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-gdi --test fuzz_a64 -- --ignored --exact --nocapture fuzz_halftone
//! The seeds and the regression inputs run on every test run in tests/fuzz_regress.rs.

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

macro_rules! bodies {
    ($($m:ident $t:ident),*) => {
        $(
            #[allow(dead_code, reason = "each body uses part of the shared harness")]
            mod $m {
                include!("fuzz_bodies/common.rs");
                include!(concat!("fuzz_bodies/", stringify!($m), ".rs"));
            }

            #[test]
            #[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS (fuzz/seeds)"]
            fn $t() {
                // fuzz/run-fuzz.sh's -max_len
                driver::run(stringify!($m), 4096, |d| {
                    $m::run(d);
                });
            }
        )*
    };
}

bodies!(
    halftone fuzz_halftone,
    blit fuzz_blit,
    stretch fuzz_stretch,
    convert fuzz_convert
);
