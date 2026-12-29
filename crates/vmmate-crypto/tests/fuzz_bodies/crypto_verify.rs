// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
// The crypto_verify fuzz entry point, shared by fuzz_targets/crypto_verify.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_crypto::ecdsa::{CurveId, PublicKey as EcKey};
use vmmate_crypto::hash::Alg;
use vmmate_crypto::rsa::PublicKey as RsaKey;

const ALGS: [Alg; 5] = [Alg::Md5, Alg::Sha1, Alg::Sha256, Alg::Sha384, Alg::Sha512];

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

pub fn run(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    // three lengths (x4 bytes) from the next bytes, then the pieces; the tail is the signature
    if rest.len() < 3 {
        return;
    }
    let (lens, body) = rest.split_at(3);
    let mut parts = Vec::new();
    let mut b = body;
    for &l in lens {
        let n = (l as usize * 4).min(b.len());
        parts.push(&b[..n]);
        b = &b[n..];
    }
    let tail = b;
    match sel % 3 {
        0 => {
            if let Ok(k) = RsaKey::new(parts[0], parts[1]) {
                let a = ALGS[(sel as usize / 3) % 5];
                let _ = k.verify_pkcs1(Some(a), parts[2], tail);
                let _ = k.verify_pkcs1(None, parts[2], tail);
                let _ = k.verify_pss(a, parts[2], tail, (sel as usize) * 3);
                let _ = k.rsavp1(tail);
            }
        }
        1 => {
            let id = if sel & 8 == 0 {
                CurveId::P256
            } else {
                CurveId::P384
            };
            let k = EcKey::new(id, parts[0], parts[1]);
            let _ = k.verify(parts[2], tail, parts[0]);
        }
        _ => {
            // fixed keys whose private keys nobody knows (hash-derived points, ecdsa::NUMS:
            // not G, whose private key is 1); nothing made here may verify
            let (id, _, x, y) = vmmate_crypto::ecdsa::NUMS[usize::from(sel & 8 != 0)];
            let k = EcKey::new(id, &hex(x), &hex(y));
            assert!(k.is_valid());
            assert!(!k.verify(parts[0], parts[1], parts[2]), "forgery");
            assert!(!k.verify_p1363(parts[0], tail), "forgery");
        }
    }
}
