// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! HMAC (RFC 2104) and PBKDF2 (RFC 8018 §5.2).
//!
//! The keyed inner and outer states are computed once (one compression each) and cloned per
//! message, so a short-message HMAC costs two compressions plus the message, and a PBKDF2 iteration
//! exactly two (Wine's tomcrypt path re-keys per finish: four).

use crate::hash::{Alg, Hasher, MAX_BLOCK, MAX_OUTPUT};

/// A keyed HMAC: the two keyed states (kept, for reuse) and the running inner hash.
#[derive(Clone)]
pub struct Hmac {
    ipad: Hasher,
    opad: Hasher,
    inner: Hasher,
}

impl Hmac {
    #[must_use]
    pub fn new(alg: Alg, key: &[u8]) -> Self {
        let bl = alg.block_len();
        let mut k = [0u8; MAX_BLOCK];
        if key.len() > bl {
            let d = Hasher::digest(alg, key);
            k[..alg.output_len()].copy_from_slice(&d[..alg.output_len()]);
        } else {
            k[..key.len()].copy_from_slice(key);
        }
        let mut ipad = Hasher::new(alg);
        let mut opad = Hasher::new(alg);
        for b in &mut k[..bl] {
            *b ^= 0x36;
        }
        ipad.update(&k[..bl]);
        for b in &mut k[..bl] {
            *b ^= 0x36 ^ 0x5c;
        }
        opad.update(&k[..bl]);
        crate::zeroize(&mut k);
        let inner = ipad.clone();
        Self { ipad, opad, inner }
    }

    #[must_use]
    pub fn alg(&self) -> Alg {
        self.inner.alg()
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    /// The MAC into `out[..output_len]`; the HMAC is ready for a new message with the same key.
    pub fn finish_into(&mut self, out: &mut [u8]) {
        let ol = self.alg().output_len();
        let mut ih = [0u8; MAX_OUTPUT];
        self.inner.finish_into(&mut ih);
        let mut o = self.opad.clone();
        o.update(&ih[..ol]);
        o.finish_into(out);
        crate::zeroize(&mut ih);
        self.inner = self.ipad.clone();
    }

    /// Back to the start of a message (same key).
    pub fn reset(&mut self) {
        self.inner = self.ipad.clone();
    }
}

/// PBKDF2 with HMAC-`alg`: fills `out` (any length up to (2^32-1) blocks; the caller bounds it).
/// `iterations` >= 1 (the caller rejects 0).
pub fn pbkdf2(alg: Alg, password: &[u8], salt: &[u8], iterations: u64, out: &mut [u8]) {
    let mac = Hmac::new(alg, password);
    pbkdf2_with(&mac, salt, iterations, out);
}

/// [`pbkdf2`] on an already keyed HMAC (bcrypt keeps one per algorithm handle call).
pub fn pbkdf2_with(mac: &Hmac, salt: &[u8], iterations: u64, out: &mut [u8]) {
    let alg = mac.alg();
    let hl = alg.output_len();
    let mut u = [0u8; MAX_OUTPUT];
    let mut t = [0u8; MAX_OUTPUT];
    // the final block of an inner or outer hash of an hl-byte message after the one keyed block:
    // message, 0x80, zeros, the length (block + hl bytes) in bits
    let bl = alg.block_len();
    let mut blk = [0u8; MAX_BLOCK];
    blk[hl] = 0x80;
    let bits = ((bl + hl) as u64) * 8;
    if alg == Alg::Md5 {
        blk[bl - 8..bl].copy_from_slice(&bits.to_le_bytes());
    } else {
        blk[bl - 8..bl].copy_from_slice(&bits.to_be_bytes());
    }
    debug_assert!(mac.ipad.total() == bl as u64 && mac.opad.total() == bl as u64);
    for (bi, chunk) in out.chunks_mut(hl).enumerate() {
        let mut m = mac.clone();
        m.update(salt);
        m.update(&(bi as u32).wrapping_add(1).to_be_bytes());
        m.finish_into(&mut u);
        t[..hl].copy_from_slice(&u[..hl]);
        for _ in 1..iterations {
            // U_j = H(opad || H(ipad || U_j-1)): one final block per side, the keyed states kept
            blk[..hl].copy_from_slice(&u[..hl]);
            mac.ipad.digest_final_block(&blk[..bl], &mut u);
            blk[..hl].copy_from_slice(&u[..hl]);
            mac.opad.digest_final_block(&blk[..bl], &mut u);
            for (x, y) in t[..hl].iter_mut().zip(&u[..hl]) {
                *x ^= y;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
    }
    crate::zeroize(&mut u);
    crate::zeroize(&mut t);
    crate::zeroize(&mut blk);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn mac(alg: Alg, k: &[u8], m: &[u8]) -> Vec<u8> {
        let mut h = Hmac::new(alg, k);
        h.update(m);
        let mut o = [0u8; 64];
        h.finish_into(&mut o);
        o[..alg.output_len()].to_vec()
    }

    #[test]
    fn rfc4231_and_rfc2202() {
        // RFC 4231 test case 2
        assert_eq!(
            mac(Alg::Sha256, b"Jefe", b"what do ya want for nothing?"),
            unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
        assert_eq!(
            mac(Alg::Sha512, b"Jefe", b"what do ya want for nothing?"),
            unhex(
                "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
            )
        );
        assert_eq!(
            mac(Alg::Sha384, b"Jefe", b"what do ya want for nothing?"),
            unhex(
                "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649"
            )
        );
        // RFC 4231 test case 6: a 131-byte key (longer than the block)
        let k = [0xaau8; 131];
        assert_eq!(
            mac(
                Alg::Sha256,
                &k,
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            unhex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54")
        );
        // RFC 2202
        assert_eq!(
            mac(Alg::Md5, b"Jefe", b"what do ya want for nothing?"),
            unhex("750c783e6ab0b503eaa86e310a5db738")
        );
        assert_eq!(
            mac(Alg::Sha1, b"Jefe", b"what do ya want for nothing?"),
            unhex("effcdf6ae5eb2fa2d27416d5f184df9c259a7c79")
        );
    }

    #[test]
    fn reuse_after_finish() {
        let mut h = Hmac::new(Alg::Sha256, b"Jefe");
        h.update(b"junk");
        let mut o = [0u8; 64];
        h.finish_into(&mut o);
        h.update(b"what do ya want for nothing?");
        h.finish_into(&mut o);
        assert_eq!(
            o[..32].to_vec(),
            unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
    }

    #[test]
    fn pbkdf2_vectors() {
        // RFC 6070 (SHA-1)
        let mut o = [0u8; 20];
        pbkdf2(Alg::Sha1, b"password", b"salt", 1, &mut o);
        assert_eq!(
            o.to_vec(),
            unhex("0c60c80f961f0e71f3a9b524af6012062fe037a6")
        );
        pbkdf2(Alg::Sha1, b"password", b"salt", 4096, &mut o);
        assert_eq!(
            o.to_vec(),
            unhex("4b007901b765489abead49d926f721d065a429c1")
        );
        let mut o = [0u8; 25];
        pbkdf2(
            Alg::Sha1,
            b"passwordPASSWORDpassword",
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            &mut o,
        );
        assert_eq!(
            o.to_vec(),
            unhex("3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038")
        );
        // RFC 7914 §11 (SHA-256)
        let mut o = [0u8; 64];
        pbkdf2(Alg::Sha256, b"passwd", b"salt", 1, &mut o);
        assert_eq!(
            o.to_vec(),
            unhex(
                "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783"
            )
        );
        let mut o = [0u8; 64];
        pbkdf2(Alg::Sha256, b"Password", b"NaCl", 80000, &mut o);
        assert_eq!(
            o.to_vec(),
            unhex(
                "4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56a1d425a1225833549adb841b51c9b3176a272bdebba1d078478f62b397f33c8d"
            )
        );
    }

    #[test]
    fn pbkdf2_fast_path_matches_naive_for_every_hash() {
        // RFC 8018 written out on the plain HMAC API (no final-block shortcut)
        fn naive(alg: Alg, p: &[u8], salt: &[u8], it: u64, out: &mut [u8]) {
            let hl = alg.output_len();
            for (bi, chunk) in out.chunks_mut(hl).enumerate() {
                let mut m = Hmac::new(alg, p);
                m.update(salt);
                m.update(&(bi as u32 + 1).to_be_bytes());
                let mut u = [0u8; 64];
                m.finish_into(&mut u);
                let mut t = u;
                for _ in 1..it {
                    let mut m = Hmac::new(alg, p);
                    m.update(&u[..hl]);
                    m.finish_into(&mut u);
                    for (x, y) in t.iter_mut().zip(u) {
                        *x ^= y;
                    }
                }
                chunk.copy_from_slice(&t[..chunk.len()]);
            }
        }
        for alg in [Alg::Md5, Alg::Sha1, Alg::Sha256, Alg::Sha384, Alg::Sha512] {
            for it in [1u64, 2, 3, 17] {
                let mut a = [0u8; 150];
                let mut b = [0u8; 150];
                pbkdf2(alg, b"pass\0word", b"sa\0lt", it, &mut a);
                naive(alg, b"pass\0word", b"sa\0lt", it, &mut b);
                assert_eq!(a, b, "{alg:?} {it}");
            }
        }
    }
}
