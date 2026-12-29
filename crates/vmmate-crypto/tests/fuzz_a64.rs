// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! The crypto_verify fuzz body (tests/fuzz_bodies, the code cargo-fuzz runs) on the shipped arch:
//! the aarch64 bignum and SHA kernels (src/bn.rs, src/hash.rs) are never reached by the x86_64
//! libFuzzer runs. On Linux under qemu-aarch64-static
//! (scripts/a64-tests.py), natively on the Mac. Two tests: every seed of
//! tests/fuzz_seeds/crypto_verify/ (Wycheproof keys and signatures, tests/fuzz_seeds/gen-seeds.py),
//! and the deterministic mutation driver (tests/fuzz32/driver.rs at the repository root), ignored, e.g.
//!   VMMATE_FUZZ32_CORPUS=crates/vmmate-crypto/tests/fuzz_seeds VMMATE_FUZZ32_OUT=/tmp/a64 VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-crypto --test fuzz_a64 -- --ignored --exact --nocapture fuzz_crypto_verify

use std::path::Path;
use vmmate_crypto::hash::Alg;
use vmmate_crypto::rsa::PublicKey;

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod crypto_verify {
    include!("fuzz_bodies/crypto_verify.rs");
}

#[test]
fn seeds() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fuzz_seeds/crypto_verify");
    let (mut n, mut rsa) = (0, 0);
    for e in std::fs::read_dir(&dir).unwrap() {
        let d = std::fs::read(e.unwrap().path()).unwrap();
        crypto_verify::run(&d);
        n += 1;
        // the RSA seeds must verify, so the body's whole PKCS#1 path runs on them
        if d[0] % 3 == 0 {
            let l: Vec<usize> = d[1..4].iter().map(|&l| 4 * l as usize).collect();
            let (k, rest) = d[4..].split_at(l[0]);
            let (ex, rest) = rest.split_at(l[1]);
            let (h, sig) = rest.split_at(l[2]);
            let alg = [Alg::Md5, Alg::Sha1, Alg::Sha256, Alg::Sha384, Alg::Sha512]
                [usize::from(d[0] / 3) % 5];
            assert!(
                PublicKey::new(k, ex)
                    .unwrap()
                    .verify_pkcs1(Some(alg), h, sig)
            );
            rsa += 1;
        }
    }
    assert!(
        n > 0 && rsa > 0,
        "{n} seeds, {rsa} RSA, in {}",
        dir.display()
    );
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS (tests/fuzz_seeds)"]
fn fuzz_crypto_verify() {
    driver::run("crypto_verify", 4096, crypto_verify::run);
}
