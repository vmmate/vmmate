// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! RSA signature verification (docs/designs/crypto-bcrypt.md §8): RSAVP1, EMSA-PKCS1-v1_5
//! and EMSA-PSS with MGF1, written from RFC 8017. Public keys only.
//!
//! PKCS#1 v1.5 is verified by encoding and comparing (RFC 8017 §8.2.2 step 3-4): the expected
//! encoded message is built from the hash and compared with all k bytes of s^e mod n. Nothing
//! of the signature is parsed, so the Bleichenbacher-2006 / BERserk family of DigestInfo-parsing
//! forgeries has nothing to work on.
//!
//! Timing: every input here is public (key, hash, signature), so the RUSTSEC-2023-0071 / Marvin
//! class (timing of private-key operations) does not apply; the code is not constant time.

use crate::bn::{self, Modulus};
use crate::hash::{self, Hasher, MAX_OUTPUT};
use core::cmp::Ordering;

/// Smallest and largest modulus we serve (bits). Outside: the caller's fallback (Wine).
pub const MIN_BITS: usize = 512;
pub const MAX_BITS: usize = 16384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// Not a key this module serves (even or tiny modulus, exponent > 64 bits ...): use another
    /// implementation.
    Unsupported,
}

#[derive(Clone)]
pub struct PublicKey {
    m: Modulus,
    e: u64,
    /// modulus length in bytes (k) and bits
    k: usize,
    bits: usize,
}

/// DigestInfo prefixes (RFC 8017 §9.2 note 1), with NULL parameters.
#[must_use]
pub fn digest_info_prefix(a: hash::Alg) -> &'static [u8] {
    match a {
        hash::Alg::Md5 => &[
            0x30, 0x20, 0x30, 0x0c, 0x06, 0x08, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x05,
            0x05, 0x00, 0x04, 0x10,
        ],
        hash::Alg::Sha1 => &[
            0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04,
            0x14,
        ],
        hash::Alg::Sha256 => &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x01, 0x05, 0x00, 0x04, 0x20,
        ],
        hash::Alg::Sha384 => &[
            0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x02, 0x05, 0x00, 0x04, 0x30,
        ],
        hash::Alg::Sha512 => &[
            0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x03, 0x05, 0x00, 0x04, 0x40,
        ],
    }
}

impl PublicKey {
    /// A key from big-endian modulus and exponent (leading zeros allowed).
    ///
    /// # Errors
    /// `Unsupported` for keys outside [`MIN_BITS`]..=[`MAX_BITS`], even moduli, and exponents that
    /// are even, < 3 or wider than 64 bits.
    pub fn new(n_be: &[u8], e_be: &[u8]) -> Result<Self, KeyError> {
        let nz = n_be.iter().position(|&b| b != 0).unwrap_or(n_be.len());
        let n_be = &n_be[nz..];
        if n_be.len() > MAX_BITS / 8 || n_be.len() < MIN_BITS / 8 {
            return Err(KeyError::Unsupported);
        }
        let limbs = n_be.len().div_ceil(8);
        let n = bn::from_be(n_be, limbs).ok_or(KeyError::Unsupported)?;
        let bits = bn::bits(&n);
        if !(MIN_BITS..=MAX_BITS).contains(&bits) {
            return Err(KeyError::Unsupported);
        }
        let ez = e_be.iter().position(|&b| b != 0).unwrap_or(e_be.len());
        let e_be = &e_be[ez..];
        if e_be.len() > 8 {
            return Err(KeyError::Unsupported);
        }
        let e = e_be.iter().fold(0u64, |a, &b| (a << 8) | u64::from(b));
        if e < 3 || e & 1 == 0 {
            return Err(KeyError::Unsupported);
        }
        let m = Modulus::new(n).ok_or(KeyError::Unsupported)?;
        Ok(Self {
            m,
            e,
            k: bits.div_ceil(8),
            bits,
        })
    }

    /// k, the modulus length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.k
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        false
    }

    #[must_use]
    pub fn bits(&self) -> usize {
        self.bits
    }

    /// RSAVP1: s^e mod n as k bytes; None when the signature is not k bytes or s >= n.
    #[must_use]
    pub fn rsavp1(&self, sig: &[u8]) -> Option<Vec<u8>> {
        if sig.len() != self.k {
            return None;
        }
        let s = bn::from_be(sig, self.m.limbs())?;
        if bn::cmp(&s, &self.m.n) != Ordering::Less {
            return None;
        }
        let m = self.m.pow_u64(&s, self.e);
        let mut em = vec![0u8; self.k];
        bn::to_be(&m, &mut em);
        Some(em)
    }

    /// RSASSA-PKCS1-v1_5 verify. `digest`: the DigestInfo's hash (the hash length must match it);
    /// None: the bare hash in the padding (TLS 1.0/1.1 MD5+SHA-1, CNG's NULL `pszAlgId`).
    #[must_use]
    pub fn verify_pkcs1(&self, digest: Option<hash::Alg>, h: &[u8], sig: &[u8]) -> bool {
        let prefix: &[u8] = match digest {
            Some(a) => {
                if h.len() != a.output_len() {
                    return false;
                }
                digest_info_prefix(a)
            }
            None => &[],
        };
        let t_len = prefix.len() + h.len();
        if self.k < t_len + 11 {
            return false;
        }
        let Some(em) = self.rsavp1(sig) else {
            return false;
        };
        // EM' = 0x00 || 0x01 || PS (0xff, k - tLen - 3 bytes) || 0x00 || T
        let ps = self.k - t_len - 3;
        let mut ok = em[0] == 0 && em[1] == 1 && em[2 + ps] == 0;
        ok &= em[2..2 + ps].iter().all(|&b| b == 0xff);
        ok &= &em[3 + ps..3 + ps + prefix.len()] == prefix;
        ok &= &em[3 + ps + prefix.len()..] == h;
        ok
    }

    /// RSASSA-PSS verify with MGF1 over the same hash, salt length exactly `salt_len`
    /// (RFC 8017 §9.1.2, emBits = modBits - 1).
    #[must_use]
    pub fn verify_pss(&self, a: hash::Alg, m_hash: &[u8], sig: &[u8], salt_len: usize) -> bool {
        let h_len = a.output_len();
        if m_hash.len() != h_len {
            return false;
        }
        let em_bits = self.bits - 1;
        let em_len = em_bits.div_ceil(8);
        if em_len < h_len.saturating_add(salt_len).saturating_add(2) {
            return false;
        }
        let Some(full) = self.rsavp1(sig) else {
            return false;
        };
        // RSAVP1 gives k bytes; EM is the last emLen of them (the first is zero when emLen < k)
        let lead = self.k - em_len;
        if full[..lead].iter().any(|&b| b != 0) {
            return false;
        }
        let em = &full[lead..];
        if em[em_len - 1] != 0xbc {
            return false;
        }
        let db_len = em_len - h_len - 1;
        let (masked_db, rest) = em.split_at(db_len);
        let hh = &rest[..h_len];
        let top_mask = 0xffu8 >> (8 * em_len - em_bits);
        if masked_db[0] & !top_mask != 0 {
            return false;
        }
        let mut db = masked_db.to_vec();
        mgf1_xor(a, hh, &mut db);
        db[0] &= top_mask;
        let zeros = em_len - h_len - salt_len - 2;
        if db[..zeros].iter().any(|&b| b != 0) || db[zeros] != 1 {
            return false;
        }
        let salt = &db[db_len - salt_len..];
        let mut hs = Hasher::new(a);
        hs.update(&[0u8; 8]);
        hs.update(m_hash);
        hs.update(salt);
        let mut h2 = [0u8; MAX_OUTPUT];
        hs.finish_into(&mut h2[..h_len]);
        h2[..h_len] == *hh
    }
}

/// `out ^= MGF1(seed, out.len())`.
pub fn mgf1_xor(a: hash::Alg, seed: &[u8], out: &mut [u8]) {
    let h_len = a.output_len();
    let mut d = [0u8; MAX_OUTPUT];
    for (ctr, chunk) in out.chunks_mut(h_len).enumerate() {
        let mut hs = Hasher::new(a);
        hs.update(seed);
        hs.update(&(ctr as u32).to_be_bytes());
        hs.finish_into(&mut d[..h_len]);
        for (o, x) in chunk.iter_mut().zip(&d) {
            *o ^= x;
        }
    }
}
