// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! Project Wycheproof vectors (C2SP/wycheproof, Apache-2.0, vendored under tests/wycheproof/ with
//! their LICENSE and SOURCE.txt: commit and sha256 of every file) against vmmate-crypto's RSA
//! PKCS#1 v1.5, RSA-PSS and ECDSA P-256/P-384 verifiers (docs/designs/crypto-bcrypt.md
//! §10).
//!
//! Every "valid" vector must verify and every "invalid" one must fail. "acceptable" vectors are
//! listed with our answer (see [`ACCEPTABLE`]); groups we do not serve (a PSS MGF1 hash other than
//! the message hash: BCRYPT_PSS_PADDING_INFO has one algorithm) are counted as skipped, never
//! silently passed.

use serde_json::Value;
use std::path::PathBuf;
use vmmate_crypto::ecdsa::{CurveId, PublicKey as EcKey};
use vmmate_crypto::hash::{Alg, Hasher};
use vmmate_crypto::rsa::PublicKey as RsaKey;

/// "acceptable" vectors and what we answer. MissingNull: a DigestInfo without the NULL parameters
/// (RFC 8017 §9.2 note 2 allows verifiers to accept it); we encode-and-compare with NULL only, so
/// it fails, as Wine (GnuTLS) does.
const ACCEPTABLE: &[(&str, bool)] = &[("MissingNull", false)];

fn hex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn alg(name: &str) -> Option<Alg> {
    match name {
        "SHA-1" => Some(Alg::Sha1),
        "SHA-256" => Some(Alg::Sha256),
        "SHA-384" => Some(Alg::Sha384),
        "SHA-512" => Some(Alg::Sha512),
        _ => None,
    }
}

fn load(name: &str) -> Value {
    let p: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "wycheproof", name]
        .iter()
        .collect();
    let s = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    serde_json::from_str(&s).expect("json")
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_else(|| panic!("field {k}"))
}

#[derive(Default)]
struct Tally {
    valid: usize,
    invalid: usize,
    acceptable: usize,
    skipped: usize,
    failures: Vec<String>,
}

impl Tally {
    fn check(&mut self, file: &str, t: &Value, ours: bool) {
        let id = t["tcId"].as_u64().unwrap_or(0);
        let flags: Vec<&str> = t["flags"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let want = match s(t, "result") {
            "valid" => {
                self.valid += 1;
                true
            }
            "invalid" => {
                self.invalid += 1;
                false
            }
            "acceptable" => {
                self.acceptable += 1;
                let Some(&(_, w)) = ACCEPTABLE.iter().find(|(f, _)| flags.contains(f)) else {
                    self.failures.push(format!(
                        "{file} #{id}: acceptable without a documented choice {flags:?}"
                    ));
                    return;
                };
                w
            }
            r => panic!("{file} #{id}: result {r}"),
        };
        if ours != want {
            self.failures.push(format!(
                "{file} #{id} ({}, {flags:?}): want {want}, got {ours}",
                s(t, "comment")
            ));
        }
    }

    fn finish(self, what: &str) {
        eprintln!(
            "wycheproof {what}: {} valid, {} invalid, {} acceptable, {} skipped, {} failures",
            self.valid,
            self.invalid,
            self.acceptable,
            self.skipped,
            self.failures.len()
        );
        assert!(self.failures.is_empty(), "{}", self.failures.join("\n"));
    }
}

/// A strict DER `SEQUENCE { INTEGER r, INTEGER s }` (X.690 §8.3, §10.1: minimal lengths,
/// minimal non-negative integers, nothing after). Test-only: BCrypt takes r || s, crypt32
/// converts DER itself.
fn der_rs(b: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    fn len(b: &[u8], i: &mut usize) -> Option<usize> {
        let f = *b.get(*i)?;
        *i += 1;
        if f < 0x80 {
            return Some(f as usize);
        }
        let n = (f & 0x7f) as usize;
        if n == 0 || n > 2 {
            return None;
        }
        let mut l = 0usize;
        for k in 0..n {
            let x = *b.get(*i + k)?;
            if k == 0 && x == 0 {
                return None;
            }
            l = (l << 8) | x as usize;
        }
        *i += n;
        (l >= 0x80).then_some(l)
    }
    fn int(b: &[u8], i: &mut usize) -> Option<Vec<u8>> {
        if *b.get(*i)? != 0x02 {
            return None;
        }
        *i += 1;
        let l = len(b, i)?;
        let v = b.get(*i..*i + l)?;
        *i += l;
        if v.is_empty() || v[0] & 0x80 != 0 || (v.len() > 1 && v[0] == 0 && v[1] & 0x80 == 0) {
            return None;
        }
        Some(v.to_vec())
    }
    let mut i = 0;
    if *b.first()? != 0x30 {
        return None;
    }
    i += 1;
    let l = len(b, &mut i)?;
    if i + l != b.len() {
        return None;
    }
    let r = int(b, &mut i)?;
    let s = int(b, &mut i)?;
    (i == b.len()).then_some((r, s))
}

fn ecdsa_file(file: &str, der: bool, t: &mut Tally) {
    let d = load(file);
    for g in d["testGroups"].as_array().expect("groups") {
        let pk = &g["publicKey"];
        let id = match s(pk, "curve") {
            "secp256r1" => CurveId::P256,
            "secp384r1" => CurveId::P384,
            c => panic!("{file}: curve {c}"),
        };
        let a = alg(s(g, "sha")).expect("hash");
        let key = EcKey::new(id, &hex(s(pk, "wx")), &hex(s(pk, "wy")));
        assert!(key.is_valid(), "{file}: Wycheproof keys are valid points");
        for tc in g["tests"].as_array().expect("tests") {
            let h = Hasher::digest(a, &hex(s(tc, "msg")));
            let h = &h[..a.output_len()];
            let sig = hex(s(tc, "sig"));
            let ours = if der {
                der_rs(&sig).is_some_and(|(r, s)| key.verify(h, &r, &s))
            } else {
                key.verify_p1363(h, &sig)
            };
            t.check(file, tc, ours);
        }
    }
}

fn rsa_file(file: &str, pss: bool, t: &mut Tally) {
    let d = load(file);
    for g in d["testGroups"].as_array().expect("groups") {
        let pk = &g["publicKey"];
        let key = RsaKey::new(&hex(s(pk, "modulus")), &hex(s(pk, "publicExponent")))
            .unwrap_or_else(|_| panic!("{file}: key served"));
        let a = alg(s(g, "sha"));
        let mgf_ok = !pss || (s(g, "mgf") == "MGF1" && alg(s(g, "mgfSha")) == a);
        let salt = g["sLen"].as_u64().unwrap_or(0) as usize;
        for tc in g["tests"].as_array().expect("tests") {
            let Some(a) = a.filter(|_| mgf_ok) else {
                t.skipped += 1;
                continue;
            };
            let h = Hasher::digest(a, &hex(s(tc, "msg")));
            let h = &h[..a.output_len()];
            let sig = hex(s(tc, "sig"));
            let ours = if pss {
                key.verify_pss(a, h, &sig, salt)
            } else {
                key.verify_pkcs1(Some(a), h, &sig)
            };
            t.check(file, tc, ours);
        }
    }
}

#[test]
fn wycheproof_ecdsa_p1363() {
    let mut t = Tally::default();
    for f in [
        "ecdsa_secp256r1_sha256_p1363_test.json",
        "ecdsa_secp256r1_sha512_p1363_test.json",
        "ecdsa_secp384r1_sha384_p1363_test.json",
        "ecdsa_secp384r1_sha512_p1363_test.json",
    ] {
        ecdsa_file(f, false, &mut t);
    }
    t.finish("ecdsa p1363");
}

#[test]
fn wycheproof_ecdsa_der() {
    let mut t = Tally::default();
    for f in [
        "ecdsa_secp256r1_sha256_test.json",
        "ecdsa_secp256r1_sha512_test.json",
        "ecdsa_secp384r1_sha256_test.json",
        "ecdsa_secp384r1_sha384_test.json",
        "ecdsa_secp384r1_sha512_test.json",
    ] {
        ecdsa_file(f, true, &mut t);
    }
    t.finish("ecdsa der");
}

#[test]
fn wycheproof_rsa_pkcs1() {
    let mut t = Tally::default();
    for f in [
        "rsa_signature_2048_sha256_test.json",
        "rsa_signature_2048_sha384_test.json",
        "rsa_signature_2048_sha512_test.json",
        "rsa_signature_3072_sha256_test.json",
        "rsa_signature_3072_sha384_test.json",
        "rsa_signature_3072_sha512_test.json",
        "rsa_signature_4096_sha256_test.json",
        "rsa_signature_4096_sha384_test.json",
        "rsa_signature_4096_sha512_test.json",
        "rsa_signature_8192_sha256_test.json",
    ] {
        rsa_file(f, false, &mut t);
    }
    t.finish("rsa pkcs1");
}

#[test]
fn wycheproof_rsa_pss() {
    let mut t = Tally::default();
    for f in [
        "rsa_pss_2048_sha1_mgf1_20_test.json",
        "rsa_pss_2048_sha256_mgf1_0_test.json",
        "rsa_pss_2048_sha256_mgf1_32_test.json",
        "rsa_pss_2048_sha384_mgf1_48_test.json",
        "rsa_pss_3072_sha256_mgf1_32_test.json",
        "rsa_pss_4096_sha256_mgf1_32_test.json",
        "rsa_pss_4096_sha384_mgf1_48_test.json",
        "rsa_pss_4096_sha512_mgf1_32_test.json",
        "rsa_pss_4096_sha512_mgf1_64_test.json",
        "rsa_pss_misc_test.json",
    ] {
        rsa_file(f, true, &mut t);
    }
    t.finish("rsa pss");
}

/// Every vendored file is run by one of the tests above and matches its sha256 in SOURCE.txt.
#[test]
fn every_vendored_file_is_run() {
    let src = include_str!("wycheproof.rs");
    // Vendored files a test outside this file runs: "aes_gcm_test.json" by src/aes.rs:993 (the GCM
    // known answers through both faces), so it is not run twice here.
    let dir: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "wycheproof"]
        .iter()
        .collect();
    let manifest = std::fs::read_to_string(dir.join("SOURCE.txt")).expect("SOURCE.txt");
    let mut listed = 0;
    for line in manifest
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let (name, sum) = line.split_once('\t').expect("file<TAB>sha256");
        let data = std::fs::read(dir.join(name)).expect("vendored file");
        let d = Hasher::digest(Alg::Sha256, &data);
        let got: String = d[..32].iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, sum, "{name}: sha256");
        listed += 1;
    }
    for e in std::fs::read_dir(dir).expect("dir") {
        let n = e.expect("entry").file_name().into_string().expect("utf-8");
        if n.ends_with(".json") {
            assert!(src.contains(&format!("\"{n}\"")), "{n} not run");
            assert!(
                manifest.contains(&format!("{n}\t")),
                "{n} not in SOURCE.txt"
            );
            listed -= 1;
        }
    }
    assert_eq!(listed, 1, "SOURCE.txt lists the json files and LICENSE");
}
