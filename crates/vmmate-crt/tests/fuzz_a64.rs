// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! The mem fuzz body (tests/fuzz_bodies/mem.rs) on the shipped arch's own code paths: mem.rs's
//! NEON copy and fill loops and its dc zva zero fill are aarch64/ARM64EC only, so x86_64 runs never
//! reach them (scripts/a64-tests.py runs this crate's tests under
//! qemu-aarch64-static on Linux, check.sh natively on the Mac). Three tests: every seed of
//! tests/fuzz_seeds/mem/, a sweep of every operation over the alignments and the lengths at the
//! size-class edges, and the deterministic mutation driver (tests/fuzz32/driver.rs at the
//! repository root), ignored, e.g.
//!   VMMATE_FUZZ32_CORPUS=crates/vmmate-crt/tests/fuzz_seeds VMMATE_FUZZ32_OUT=/tmp/a64 VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-crt --test fuzz_a64 -- --ignored --exact --nocapture fuzz_mem
//! (or python3 -I scripts/a64-tests.py --fuzz 600). Test builds keep debug assertions and overflow
//! checks.

use std::path::Path;

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod mem {
    include!("fuzz_bodies/mem.rs");
}

/// The input bytes that make In::range(lo, _) return lo + v (its uniform branch).
fn val(v: usize) -> [u8; 4] {
    [3, v as u8, (v >> 8) as u8, (v >> 16) as u8]
}

#[test]
fn seeds() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fuzz_seeds/mem");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        assert!(mem::run(&std::fs::read(&p).unwrap()) > 0);
        n += 1;
    }
    assert!(n > 0, "no seeds in {}", dir.display());
}

#[test]
fn sweep_alignments_and_size_classes() {
    let lens = [
        0, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 66, 127, 128, 129, 191, 192,
        255, 256, 257, 300, 1000, 4095, 4096,
    ];
    let mut runs = 0;
    for op in 0u8..7 {
        for off in [0, 1, 2, 7, 8, 15, 16, 31, 32, 63] {
            for &n in &lens {
                // wcslen takes units, up to 2048
                let n = if op == 6 { n.min(2048) } else { n };
                for tail in [[0u8; 4], [0x11, 0x5a, 0xc3, 0x0f]] {
                    let mut input = vec![op];
                    input.extend(val(off));
                    if op == 2 {
                        // memset: a non-zero byte, then the length
                        input.extend([1, 0xa5, 3]);
                        input.extend(&val(n)[1..]);
                    } else {
                        input.extend(val(n));
                    }
                    input.extend(tail);
                    runs += mem::run(&input);
                }
            }
        }
    }
    // memset zero fills on the dc zva path, at every offset
    for off in 0..64 {
        for n in [32_768, 32_769, 40_000 + off * 7, 70_000] {
            let mut input = vec![2];
            input.extend(val(off));
            input.extend([0, 0]);
            input.extend(val(n - 32_768));
            runs += mem::run(&input);
        }
    }
    eprintln!("mem sweep: {runs} runs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS (tests/fuzz_seeds)"]
fn fuzz_mem() {
    driver::run("mem", 4096, |d| {
        mem::run(d);
    });
}
