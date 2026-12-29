//! vmmate-crypto's signature verifiers on attacker-chosen inputs
//! (docs/designs/crypto-bcrypt.md §8): RSA keys from arbitrary modulus/exponent bytes with PKCS#1 v1.5
//! (with and without DigestInfo) and PSS (arbitrary salt length), ECDSA P-256/P-384 points and
//! signatures. No input may panic; against fixed P-256/P-384 keys whose private keys nobody knows
//! (ecdsa::NUMS) nothing the fuzzer makes may verify (that would be a forgery).
#![no_main]

include!("../../crates/vmmate-crypto/tests/fuzz_bodies/crypto_verify.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));
