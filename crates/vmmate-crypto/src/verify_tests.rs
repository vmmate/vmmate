// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! RSA and ECDSA verification against RustCrypto (`rsa`, `p256`, `p384`: host dev-dependencies only,
//! never linked into a DLL) as the signing oracle, plus no-panic runs on random inputs.

use crate::ecdsa::{self, CurveId};
use crate::hash::{self, Hasher};
use crate::rsa::{self as ours, PublicKey};
use rand::rngs::StdRng;
use rand::{Rng, RngCore, SeedableRng};
use rsa::traits::PublicKeyParts;
use rsa::{Pkcs1v15Sign, Pss, RsaPrivateKey};

fn digest(a: hash::Alg, m: &[u8]) -> Vec<u8> {
    Hasher::digest(a, m)[..a.output_len()].to_vec()
}

fn flip(v: &[u8], bit: usize) -> Vec<u8> {
    let mut w = v.to_vec();
    w[bit / 8] ^= 1 << (bit % 8);
    w
}

fn rsa_key(rng: &mut StdRng, bits: usize) -> (RsaPrivateKey, PublicKey) {
    let sk = RsaPrivateKey::new(rng, bits).expect("keygen");
    let pk = PublicKey::new(&sk.n().to_bytes_be(), &sk.e().to_bytes_be()).expect("our key");
    assert_eq!(pk.bits(), sk.n().bits());
    (sk, pk)
}

#[test]
fn rsa_pkcs1_and_pss_against_oracle() {
    let mut rng = StdRng::seed_from_u64(0x5eed_c0de);
    // 1025 bits: emLen = k - 1 for PSS (the leading byte path); 2048 the common case
    for bits in [1024usize, 1025, 2048] {
        let (sk, pk) = rsa_key(&mut rng, bits);
        let msg = b"vmmate crypt32-1";
        let algs: [(hash::Alg, Pkcs1v15Sign); 4] = [
            (hash::Alg::Sha1, Pkcs1v15Sign::new::<sha1::Sha1>()),
            (hash::Alg::Sha256, Pkcs1v15Sign::new::<sha2::Sha256>()),
            (hash::Alg::Sha384, Pkcs1v15Sign::new::<sha2::Sha384>()),
            (hash::Alg::Sha512, Pkcs1v15Sign::new::<sha2::Sha512>()),
        ];
        for (a, scheme) in algs {
            let h = digest(a, msg);
            let sig = sk.sign(scheme, &h).unwrap();
            assert!(pk.verify_pkcs1(Some(a), &h, &sig), "{bits} {a:?}");
            assert!(!pk.verify_pkcs1(Some(a), &flip(&h, 3), &sig));
            for bit in [0, 7, 100, sig.len() * 8 - 1] {
                assert!(!pk.verify_pkcs1(Some(a), &h, &flip(&sig, bit)));
            }
            assert!(!pk.verify_pkcs1(None, &h, &sig), "prefix required");
            let other = if a == hash::Alg::Sha1 {
                hash::Alg::Sha256
            } else {
                hash::Alg::Sha1
            };
            assert!(!pk.verify_pkcs1(Some(other), &digest(other, msg), &sig));
        }
        // the bare-hash form (CNG pszAlgId = NULL): MD5+SHA-1 36 bytes
        let mut h = digest(hash::Alg::Md5, msg);
        h.extend(digest(hash::Alg::Sha1, msg));
        let sig = sk.sign(Pkcs1v15Sign::new_unprefixed(), &h).unwrap();
        assert!(pk.verify_pkcs1(None, &h, &sig));
        assert!(!pk.verify_pkcs1(Some(hash::Alg::Sha1), &h[16..], &sig));
        // MD5 DigestInfo through the unprefixed signer (no OID-enabled md5 oracle)
        let h5 = digest(hash::Alg::Md5, msg);
        let mut t = ours::digest_info_prefix(hash::Alg::Md5).to_vec();
        t.extend(&h5);
        let sig = sk.sign(Pkcs1v15Sign::new_unprefixed(), &t).unwrap();
        assert!(pk.verify_pkcs1(Some(hash::Alg::Md5), &h5, &sig));
        // signature length must be k; s >= n refused
        assert!(!pk.verify_pkcs1(Some(hash::Alg::Md5), &h5, &sig[1..]));
        let mut long = vec![0u8];
        long.extend(&sig);
        assert!(!pk.verify_pkcs1(Some(hash::Alg::Md5), &h5, &long));
        let n = sk.n().to_bytes_be();
        let mut padded = vec![0u8; pk.len() - n.len()];
        padded.extend(&n);
        assert!(pk.rsavp1(&padded).is_none(), "s = n");

        // PSS: salt lengths 0, 20, hLen, and a mismatch
        for (a, salt) in [
            (hash::Alg::Sha256, 32usize),
            (hash::Alg::Sha256, 0),
            (hash::Alg::Sha1, 20),
            (hash::Alg::Sha384, 48),
            (hash::Alg::Sha512, 10),
        ] {
            let h = digest(a, msg);
            let scheme = match a {
                hash::Alg::Sha1 => Pss::new_with_salt::<sha1::Sha1>(salt),
                hash::Alg::Sha256 => Pss::new_with_salt::<sha2::Sha256>(salt),
                hash::Alg::Sha384 => Pss::new_with_salt::<sha2::Sha384>(salt),
                _ => Pss::new_with_salt::<sha2::Sha512>(salt),
            };
            let sig = sk.sign_with_rng(&mut rng, scheme, &h).unwrap();
            assert!(pk.verify_pss(a, &h, &sig, salt), "{bits} {a:?} salt {salt}");
            assert!(!pk.verify_pss(a, &h, &sig, salt + 1));
            if salt > 0 {
                assert!(!pk.verify_pss(a, &h, &sig, salt - 1));
            }
            assert!(!pk.verify_pss(a, &flip(&h, 9), &sig, salt));
            assert!(!pk.verify_pss(a, &h, &flip(&sig, 77), salt));
            assert!(!pk.verify_pss(a, &h, &sig, usize::MAX));
            assert!(!pk.verify_pkcs1(Some(a), &h, &sig));
        }
    }
}

#[test]
fn rsa_key_bounds() {
    let mut n = vec![0xffu8; 64];
    assert!(PublicKey::new(&n, &[1, 0, 1]).is_ok());
    assert!(PublicKey::new(&n, &[1]).is_err(), "e = 1");
    assert!(PublicKey::new(&n, &[0]).is_err(), "e = 0");
    assert!(PublicKey::new(&n, &[]).is_err(), "no exponent");
    assert!(PublicKey::new(&n, &[1, 0, 0]).is_err(), "even e");
    assert!(PublicKey::new(&n, &[1; 9]).is_err(), "e > 64 bits");
    assert!(PublicKey::new(&n[1..], &[3]).is_err(), "504 bits");
    n[63] = 0xfe;
    assert!(PublicKey::new(&n, &[3]).is_err(), "even modulus");
    assert!(PublicKey::new(&[], &[3]).is_err());
    assert!(
        PublicKey::new(&vec![0u8; 3000], &[3]).is_err(),
        "zero modulus"
    );
    let mut big = vec![0u8; 100];
    big.extend(vec![0xffu8; 2048]);
    assert!(
        PublicKey::new(&big, &[3]).is_ok(),
        "16384 bits with leading zeros"
    );
    assert!(
        PublicKey::new(&vec![0xffu8; 2049], &[3]).is_err(),
        "16392 bits"
    );
}

#[test]
fn ecdsa_against_oracle() {
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    let mut rng = StdRng::seed_from_u64(0xecd5a);
    for round in 0..24 {
        let mut h = vec![0u8; [20usize, 32, 48, 64][round % 4]];
        rng.fill_bytes(&mut h);
        // P-256
        let sk = p256::ecdsa::SigningKey::random(&mut rng);
        let ep = sk.verifying_key().to_encoded_point(false);
        let pk = ecdsa::PublicKey::new(CurveId::P256, ep.x().unwrap(), ep.y().unwrap());
        assert!(pk.is_valid());
        let sig: p256::ecdsa::Signature = sk.sign_prehash(&h).unwrap();
        let b = sig.to_bytes();
        assert!(pk.verify(&h, &b[..32], &b[32..]), "P-256 round {round}");
        assert!(!pk.verify(&flip(&h, 5), &b[..32], &b[32..]));
        assert!(!pk.verify(&h, &flip(&b[..32], 200), &b[32..]));
        assert!(!pk.verify(&h, &b[..32], &flip(&b[32..], 0)));
        assert!(!pk.verify(&h, &b[32..], &b[..32]));
        // a shorter hash is a different e; a longer one is truncated to the order's 32 bytes
        assert_eq!(
            pk.verify(&h[..h.len() - 1], &b[..32], &b[32..]),
            h.len() > 32
        );
        // leading zeros on r/s are accepted (Wine's halves parse as integers)
        let mut r0 = vec![0u8; 3];
        r0.extend(&b[..32]);
        assert!(pk.verify(&h, &r0, &b[32..]));
        // P-384 (prehash >= 24 bytes for the oracle)
        if h.len() >= 24 {
            let sk = p384::ecdsa::SigningKey::random(&mut rng);
            let ep = sk.verifying_key().to_encoded_point(false);
            let pk = ecdsa::PublicKey::new(CurveId::P384, ep.x().unwrap(), ep.y().unwrap());
            assert!(pk.is_valid());
            let sig: p384::ecdsa::Signature = sk.sign_prehash(&h).unwrap();
            let b = sig.to_bytes();
            assert!(pk.verify(&h, &b[..48], &b[48..]), "P-384 round {round}");
            assert!(!pk.verify(&flip(&h, 1), &b[..48], &b[48..]));
            assert!(!pk.verify(&h, &b[..48], &flip(&b[48..], 300)));
        }
    }
}

#[test]
fn ecdsa_range_and_point_checks() {
    let mut rng = StdRng::seed_from_u64(7);
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    let sk = p256::ecdsa::SigningKey::random(&mut rng);
    let ep = sk.verifying_key().to_encoded_point(false);
    let (x, y) = (ep.x().unwrap().to_vec(), ep.y().unwrap().to_vec());
    let pk = ecdsa::PublicKey::new(CurveId::P256, &x, &y);
    let h = [0x42u8; 32];
    let sig: p256::ecdsa::Signature = sk.sign_prehash(&h).unwrap();
    let b = sig.to_bytes();
    let n = hex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
    let zero = [0u8; 32];
    assert!(!pk.verify(&h, &zero, &b[32..]), "r = 0");
    assert!(!pk.verify(&h, &b[..32], &zero), "s = 0");
    assert!(!pk.verify(&h, &n, &b[32..]), "r = n");
    assert!(!pk.verify(&h, &b[..32], &n), "s = n");
    assert!(
        !pk.verify(&h, &[0xff; 33], &b[32..]),
        "r wider than the field"
    );
    assert!(!pk.verify(&[], &b[..32], &b[32..]), "empty hash");
    // s and n - s: both verify (ECDSA malleability, as Windows and GnuTLS accept)
    let mut ns = [0u64; 4];
    crate::bn::from_be_into(&n, &mut ns);
    let mut s = [0u64; 4];
    crate::bn::from_be_into(&b[32..], &mut s);
    crate::bn::sub_assign(&mut ns, &s);
    let mut neg = [0u8; 32];
    crate::bn::to_be(&ns, &mut neg);
    assert!(pk.verify(&h, &b[..32], &neg));
    // off-curve point and coordinates >= p
    let bad = ecdsa::PublicKey::new(CurveId::P256, &x, &flip(&y, 0));
    assert!(!bad.is_valid());
    assert!(!bad.verify(&h, &b[..32], &b[32..]));
    let p = hex("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff");
    assert!(!ecdsa::PublicKey::new(CurveId::P256, &p, &y).is_valid());
    assert!(!ecdsa::PublicKey::new(CurveId::P256, &zero, &zero).is_valid());
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// The parsers and verifiers on random keys and signatures never panic (the fuzz target's body,
/// deterministic and bounded).
#[test]
fn random_inputs_never_panic() {
    let mut rng = StdRng::seed_from_u64(0xf022);
    let mut accepted = 0;
    for i in 0..4000 {
        let nl = rng.gen_range(0..300);
        let mut n = vec![0u8; nl];
        rng.fill_bytes(&mut n);
        if let Some(b) = n.last_mut() {
            *b |= 1;
        }
        let e = [1u8, 0, 1];
        if let Ok(pk) = PublicKey::new(&n, &e) {
            let mut sig = vec![
                0u8;
                if i % 3 == 0 {
                    pk.len()
                } else {
                    rng.gen_range(0..300)
                }
            ];
            rng.fill_bytes(&mut sig);
            let mut h = vec![0u8; rng.gen_range(0..80)];
            rng.fill_bytes(&mut h);
            accepted += usize::from(pk.verify_pkcs1(None, &h, &sig));
            accepted += usize::from(pk.verify_pkcs1(Some(hash::Alg::Sha256), &h, &sig));
            accepted += usize::from(pk.verify_pss(hash::Alg::Sha1, &h, &sig, rng.gen_range(0..64)));
        }
        let id = if i % 2 == 0 {
            CurveId::P256
        } else {
            CurveId::P384
        };
        let mut buf = vec![0u8; rng.gen_range(0..120)];
        rng.fill_bytes(&mut buf);
        let (x, rest) = buf.split_at(buf.len() / 3);
        let (y, r) = rest.split_at(rest.len() / 2);
        let pk = ecdsa::PublicKey::new(id, x, y);
        accepted += usize::from(pk.verify(r, x, y));
    }
    assert_eq!(accepted, 0);
}

/// The fuzz target's fixed keys: re-derived from their seeds (hash of the seed is x, earlier
/// counters give no point, y even), valid points, and random signatures never verify on them.
#[test]
fn nums_points_derive() {
    let mut rng = StdRng::seed_from_u64(0x5eed_0007);
    for (id, seed, x, y) in ecdsa::NUMS {
        let (a, len) = match id {
            CurveId::P256 => (hash::Alg::Sha256, 32),
            CurveId::P384 => (hash::Alg::Sha384, 48),
        };
        let (stem, ctr) = seed.rsplit_once(' ').expect("counter");
        let ctr: u32 = ctr.parse().expect("counter");
        let xh = hex(x);
        assert_eq!(&Hasher::digest(a, seed.as_bytes())[..len], &xh[..]);
        assert_eq!(hex(y).last().copied().unwrap_or(1) & 1, 0, "even y");
        let pk = ecdsa::PublicKey::new(id, &xh, &hex(y));
        assert!(pk.is_valid());
        // no earlier counter gives a point with either root
        for c in 0..ctr {
            let xc = Hasher::digest(a, format!("{stem} {c}").as_bytes());
            let xc = &xc[..len];
            // a point with x = xc exists iff some y is valid; y is unknown here, so the oracle's
            // decompression decides
            let ok = match id {
                CurveId::P256 => {
                    let mut enc = vec![2u8];
                    enc.extend_from_slice(xc);
                    p256::PublicKey::from_sec1_bytes(&enc).is_ok()
                }
                CurveId::P384 => {
                    let mut enc = vec![2u8];
                    enc.extend_from_slice(xc);
                    p384::PublicKey::from_sec1_bytes(&enc).is_ok()
                }
            };
            assert!(!ok, "{stem} {c} already gives a point");
        }
        for _ in 0..500 {
            let mut h = vec![0u8; len];
            let mut sig = vec![0u8; 2 * len];
            rng.fill_bytes(&mut h);
            rng.fill_bytes(&mut sig);
            assert!(!pk.verify_p1363(&h, &sig));
        }
    }
}

/// Throughput of the verifiers on the host (cargo test --release -- --ignored --nocapture verify_speed).
#[test]
#[ignore = "timing; run by hand"]
fn verify_speed() {
    use p256::ecdsa::signature::hazmat::PrehashSigner;
    let mut rng = StdRng::seed_from_u64(1);
    for bits in [2048usize, 3072, 4096] {
        let (sk, _) = rsa_key(&mut rng, bits);
        let h = digest(hash::Alg::Sha256, b"x");
        let sig = sk.sign(Pkcs1v15Sign::new::<sha2::Sha256>(), &h).unwrap();
        let (n, e) = (sk.n().to_bytes_be(), sk.e().to_bytes_be());
        // min and median of 9 repetitions of 1000 (load noise only ever adds time)
        let stats = |f: &dyn Fn()| {
            let mut v: Vec<f64> = (0..9)
                .map(|_| {
                    let t = std::time::Instant::now();
                    for _ in 0..1000 {
                        f();
                    }
                    t.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            v.sort_by(f64::total_cmp);
            (v[0], v[4])
        };
        let (mi, me) = stats(&|| {
            let pk = PublicKey::new(&n, &e).unwrap();
            assert!(pk.verify_pkcs1(Some(hash::Alg::Sha256), &h, &sig));
        });
        println!("RSA-{bits} import+verify: min {mi:.1} us, median {me:.1} us");
        let pk = PublicKey::new(&n, &e).unwrap();
        let (mi, me) = stats(&|| assert!(pk.verify_pkcs1(Some(hash::Alg::Sha256), &h, &sig)));
        println!("RSA-{bits} verify: min {mi:.1} us, median {me:.1} us");
    }
    let sk = p256::ecdsa::SigningKey::random(&mut rng);
    let ep = sk.verifying_key().to_encoded_point(false);
    let h = [9u8; 32];
    let sig: p256::ecdsa::Signature = sk.sign_prehash(&h).unwrap();
    let b = sig.to_bytes();
    let t = std::time::Instant::now();
    for _ in 0..2000 {
        let pk = ecdsa::PublicKey::new(CurveId::P256, ep.x().unwrap(), ep.y().unwrap());
        assert!(pk.verify(&h, &b[..32], &b[32..]));
    }
    println!(
        "P-256 import+verify: {:.1} us",
        t.elapsed().as_secs_f64() * 1e6 / 2000.0
    );
    let sk = p384::ecdsa::SigningKey::random(&mut rng);
    let ep = sk.verifying_key().to_encoded_point(false);
    let h = [9u8; 48];
    let sig: p384::ecdsa::Signature = sk.sign_prehash(&h).unwrap();
    let b = sig.to_bytes();
    let t = std::time::Instant::now();
    for _ in 0..1000 {
        let pk = ecdsa::PublicKey::new(CurveId::P384, ep.x().unwrap(), ep.y().unwrap());
        assert!(pk.verify(&h, &b[..48], &b[48..]));
    }
    println!(
        "P-384 import+verify: {:.1} us",
        t.elapsed().as_secs_f64() * 1e6 / 1000.0
    );
}
