// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! AES (FIPS 197) on the ARMv8 AES instructions, and its modes: ECB, CBC, CFB8 (SP 800-38A), CTR,
//! GCM (SP 800-38D, any nonce length >= 1, tags of 1..16 bytes), RFC 3394 key wrap.
//!
//! Every function here works on whole blocks the caller sized; the chaining value of CBC/CFB8 is
//! the caller's (bcrypt keeps it in the key across calls).

use crate::arm;

/// True when a test runs the ARM64EC face's kernel sequence on the aarch64 host
/// ([`tests::on_ec_face`]): CTR without the eight-block kernel, GHASH with [`arm::ghash8_lean`]. Always
/// false outside tests.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn ec_face() -> bool {
    #[cfg(test)]
    return tests::EC_FACE.with(core::cell::Cell::get);
    #[cfg(not(test))]
    false
}

/// An expanded AES key: encryption and decryption round keys. Wiped on drop.
pub struct Aes {
    ek: [u8; 240],
    dk: [u8; 240],
    rounds: usize,
}

impl Drop for Aes {
    fn drop(&mut self) {
        crate::zeroize(&mut self.ek);
        crate::zeroize(&mut self.dk);
    }
}

const RCON: [u32; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

impl Aes {
    /// A key of 16, 24 or 32 bytes; None for any other length. The schedule is expanded in place
    /// in the heap object (no copy of the round keys is left on the stack); call it under
    /// [`crate::Dit`] when the key is secret.
    #[must_use]
    pub fn new(key: &[u8]) -> Option<Box<Self>> {
        let nk = match key.len() {
            16 => 4,
            24 => 6,
            32 => 8,
            _ => return None,
        };
        let rounds = nk + 6;
        let total = 4 * (rounds + 1);
        let mut s = Box::new(Self {
            ek: [0; 240],
            dk: [0; 240],
            rounds,
        });
        // little-endian words in ek itself: byte 0 of the key is byte 0 of the round key
        let word = |ek: &[u8; 240], i: usize| {
            u32::from_le_bytes([ek[4 * i], ek[4 * i + 1], ek[4 * i + 2], ek[4 * i + 3]])
        };
        s.ek[..key.len()].copy_from_slice(key);
        for i in nk..total {
            let mut t = word(&s.ek, i - 1);
            if i % nk == 0 {
                // SAFETY: FEAT_AES is present on every core this face runs on.
                t = unsafe { arm::sub_word(t.rotate_right(8)) } ^ RCON[i / nk - 1];
            } else if nk > 6 && i % nk == 4 {
                // SAFETY: as above.
                t = unsafe { arm::sub_word(t) };
            }
            let v = word(&s.ek, i - nk) ^ t;
            s.ek[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        // equivalent inverse cipher: dk[0] = ek[Nr], dk[i] = InvMixColumns(ek[Nr-i]), dk[Nr] = ek[0]
        let Self { ek, dk, .. } = &mut *s;
        for i in 0..=rounds {
            let src = (rounds - i) * 16;
            let (a, b) = (i * 16, i * 16 + 16);
            dk[a..b].copy_from_slice(&ek[src..src + 16]);
            if i != 0 && i != rounds {
                // SAFETY: 16 bytes inside dk.
                unsafe { arm::inv_mix(dk[a..b].as_mut_ptr()) };
            }
        }
        Some(s)
    }

    #[must_use]
    pub fn rounds(&self) -> usize {
        self.rounds
    }

    pub fn encrypt_block(&self, b: &mut [u8; 16]) {
        // SAFETY: (rounds+1)*16 <= 240 key bytes; one block.
        unsafe { arm::aes_enc1(self.ek.as_ptr(), self.rounds, b.as_mut_ptr()) }
    }

    pub fn decrypt_block(&self, b: &mut [u8; 16]) {
        // SAFETY: as encrypt_block.
        unsafe { arm::aes_dec1(self.dk.as_ptr(), self.rounds, b.as_mut_ptr()) }
    }

    fn enc4(&self, b: &mut [u8; 64]) {
        // SAFETY: as encrypt_block, four blocks.
        unsafe { arm::aes_enc4(self.ek.as_ptr(), self.rounds, b.as_mut_ptr()) }
    }

    fn dec4(&self, b: &mut [u8; 64]) {
        // SAFETY: as encrypt_block, four blocks.
        unsafe { arm::aes_dec4(self.dk.as_ptr(), self.rounds, b.as_mut_ptr()) }
    }

    /// ECB over `data` in place (a multiple of 16 bytes).
    pub fn ecb_encrypt(&self, data: &mut [u8]) {
        self.ecb(data, true);
    }

    pub fn ecb_decrypt(&self, data: &mut [u8]) {
        self.ecb(data, false);
    }

    fn ecb(&self, data: &mut [u8], enc: bool) {
        debug_assert!(data.len().is_multiple_of(16));
        let (quads, rest) = data.as_chunks_mut::<64>();
        for b in quads {
            if enc { self.enc4(b) } else { self.dec4(b) }
        }
        for b in rest.as_chunks_mut::<16>().0 {
            if enc {
                self.encrypt_block(b)
            } else {
                self.decrypt_block(b)
            }
        }
    }

    /// CBC encryption in place; `iv` becomes the last ciphertext block.
    pub fn cbc_encrypt(&self, iv: &mut [u8; 16], data: &mut [u8]) {
        debug_assert!(data.len().is_multiple_of(16));
        // SAFETY: (rounds+1)*16 key bytes; the IV; data.len()/16 whole blocks.
        unsafe {
            arm::aes_cbc_enc(
                self.ek.as_ptr(),
                self.rounds,
                iv.as_mut_ptr(),
                data.as_mut_ptr(),
                data.len() / 16,
            )
        }
    }

    /// CBC decryption in place; `iv` becomes the last ciphertext block.
    pub fn cbc_decrypt(&self, iv: &mut [u8; 16], data: &mut [u8]) {
        debug_assert!(data.len().is_multiple_of(16));
        let mut prev = *iv;
        let (quads, rest) = data.as_chunks_mut::<64>();
        for b in quads {
            let ct = *b;
            self.dec4(b);
            for i in 0..16 {
                b[i] ^= prev[i];
            }
            for i in 16..64 {
                b[i] ^= ct[i - 16];
            }
            prev.copy_from_slice(&ct[48..]);
        }
        for b in rest.as_chunks_mut::<16>().0 {
            let ct = *b;
            self.decrypt_block(b);
            for (x, y) in b.iter_mut().zip(prev) {
                *x ^= y;
            }
            prev = ct;
        }
        *iv = prev;
    }

    /// CFB with 8-bit segments (SP 800-38A §6.3, s = 8), any length; `iv` is the shift register.
    pub fn cfb8(&self, iv: &mut [u8; 16], data: &mut [u8], enc: bool) {
        for x in data.iter_mut() {
            let mut o = *iv;
            self.encrypt_block(&mut o);
            let c = if enc {
                *x ^= o[0];
                *x
            } else {
                let c = *x;
                *x ^= o[0];
                c
            };
            iv.copy_within(1.., 0);
            iv[15] = c;
        }
    }

    /// CTR with a 32-bit big-endian counter in the last 4 bytes of `ctr` (GCM's inc32), in place.
    /// `ctr` is advanced past the blocks used.
    pub fn ctr32(&self, ctr: &mut [u8; 16], data: &mut [u8]) {
        let next = |c: &mut [u8; 16]| {
            let n = u32::from_be_bytes([c[12], c[13], c[14], c[15]]).wrapping_add(1);
            c[12..].copy_from_slice(&n.to_be_bytes());
        };
        // the aarch64 face: eight blocks at a time with the keys in v16-v30 (ARM64EC may not use them)
        #[cfg(target_arch = "aarch64")]
        let data = {
            let eights = if ec_face() { 0 } else { data.len() / 128 };
            // SAFETY: the 240-byte schedule, the counter block, `eights` whole 128-byte groups.
            unsafe {
                arm::aes_ctr32_8(
                    &self.ek,
                    self.rounds,
                    ctr.as_mut_ptr(),
                    data.as_mut_ptr(),
                    eights,
                )
            };
            &mut data[eights * 128..]
        };
        let groups = data.len() / 64;
        // SAFETY: (rounds+1)*16 key bytes, the counter block, `groups` whole 64-byte groups.
        unsafe {
            arm::aes_ctr32_4(
                self.ek.as_ptr(),
                self.rounds,
                ctr.as_mut_ptr(),
                data.as_mut_ptr(),
                groups,
            );
        }
        let rest = &mut data[groups * 64..];
        for c in rest.chunks_mut(16) {
            let mut b = *ctr;
            next(ctr);
            self.encrypt_block(&mut b);
            for (x, y) in c.iter_mut().zip(b) {
                *x ^= y;
            }
        }
    }
}

/// GCM state for one message (SP 800-38D): H and J0 from the key and nonce.
pub struct Gcm<'a> {
    aes: &'a Aes,
    /// H, H^2, ..., H^8, bit-reflected per byte (the aggregated GHASH's table; H first)
    htab: [u8; 128],
    j0: [u8; 16],
}

impl Drop for Gcm<'_> {
    fn drop(&mut self) {
        crate::zeroize(&mut self.htab);
        crate::zeroize(&mut self.j0);
    }
}

impl<'a> Gcm<'a> {
    /// Runs `f` on the GCM state for `aes` and `nonce` (H, its powers and J0 live in this one stack
    /// frame, wiped on return, never moved); None for an empty nonce.
    pub fn with<R>(aes: &'a Aes, nonce: &[u8], f: impl FnOnce(&Gcm<'a>) -> R) -> Option<R> {
        if nonce.is_empty() {
            return None;
        }
        let mut g = Self {
            aes,
            htab: [0; 128],
            j0: [0; 16],
        };
        g.init(nonce);
        Some(f(&g))
    }

    /// A movable state for the tests (production code goes through [`Gcm::with`]).
    #[cfg(test)]
    fn new(aes: &'a Aes, nonce: &[u8]) -> Option<Self> {
        if nonce.is_empty() {
            return None;
        }
        let mut g = Self {
            aes,
            htab: [0; 128],
            j0: [0; 16],
        };
        g.init(nonce);
        Some(g)
    }

    fn init(&mut self, nonce: &[u8]) {
        let h = &mut self.htab[..16];
        h.fill(0);
        let h: &mut [u8; 16] = h.try_into().unwrap_or_else(|_| unreachable!());
        self.aes.encrypt_block(h);
        // SAFETY: 16 bytes.
        unsafe { arm::rbit16(h.as_mut_ptr()) };
        // H^(k+1) = H^k * H: GHASH of the block H^k (normal bit order) from zero
        for k in 1..8 {
            let mut prev = [0u8; 16];
            prev.copy_from_slice(&self.htab[(k - 1) * 16..k * 16]);
            // SAFETY: 16 bytes.
            unsafe { arm::rbit16(prev.as_mut_ptr()) };
            let mut x = [0u8; 16];
            self.ghash_blocks(&mut x, &prev);
            self.htab[k * 16..k * 16 + 16].copy_from_slice(&x);
            crate::zeroize(&mut prev);
            crate::zeroize(&mut x);
        }
        if nonce.len() == 12 {
            self.j0[..12].copy_from_slice(nonce);
            self.j0[15] = 1;
        } else {
            let mut x = [0u8; 16];
            self.ghash_padded(&mut x, nonce);
            let mut lb = [0u8; 16];
            lb[8..].copy_from_slice(&((nonce.len() as u64) * 8).to_be_bytes());
            self.ghash_blocks(&mut x, &lb);
            // SAFETY: 16 bytes.
            unsafe { arm::rbit16(x.as_mut_ptr()) };
            self.j0 = x;
            crate::zeroize(&mut x);
        }
    }

    fn ghash_blocks(&self, x: &mut [u8; 16], data: &[u8]) {
        debug_assert!(data.len().is_multiple_of(16));
        // eight blocks per reduction: on the aarch64 face with H..H^8 in v16-v23, on ARM64EC (which may
        // not use them) reloaded from the table per group
        let data = {
            let eights = data.len() / 128;
            // SAFETY: 16-byte x, the 128-byte table, `eights` whole 128-byte groups.
            #[cfg(target_arch = "aarch64")]
            unsafe {
                if ec_face() {
                    arm::ghash8_lean(x.as_mut_ptr(), &self.htab, data.as_ptr(), eights)
                } else {
                    arm::ghash8(x.as_mut_ptr(), &self.htab, data.as_ptr(), eights)
                }
            };
            // SAFETY: as above.
            #[cfg(target_arch = "arm64ec")]
            unsafe {
                arm::ghash8_lean(x.as_mut_ptr(), &self.htab, data.as_ptr(), eights)
            };
            &data[eights * 128..]
        };
        let groups = data.len() / 64;
        // SAFETY: 16-byte x, the table (H first; ghash4 reads 64 bytes), whole groups then whole blocks.
        unsafe {
            arm::ghash4(x.as_mut_ptr(), self.htab.as_ptr(), data.as_ptr(), groups);
            arm::ghash(
                x.as_mut_ptr(),
                self.htab.as_ptr(),
                data.as_ptr().add(groups * 64),
                (data.len() - groups * 64) / 16,
            );
        }
    }

    /// GHASH over `data` zero-padded to a whole block.
    fn ghash_padded(&self, x: &mut [u8; 16], data: &[u8]) {
        let full = data.len() / 16 * 16;
        self.ghash_blocks(x, &data[..full]);
        if full < data.len() {
            let mut last = [0u8; 16];
            last[..data.len() - full].copy_from_slice(&data[full..]);
            self.ghash_blocks(x, &last);
        }
    }

    /// GHASH more AAD or ciphertext into the running state `x` (the GHASH domain; opaque to the
    /// caller). A part that is not a whole number of blocks is zero-padded: only the last part of
    /// the AAD and the last part of the ciphertext may be partial (SP 800-38D).
    pub fn ghash_update(&self, x: &mut [u8; 16], data: &[u8]) {
        self.ghash_padded(x, data);
    }

    /// The full tag from the GHASH state `x` over `aad_len` bytes of AAD and `ct_len` bytes of
    /// ciphertext.
    #[must_use]
    pub fn finish(&self, x: &[u8; 16], aad_len: u64, ct_len: u64) -> [u8; 16] {
        let mut s = *x;
        let mut lb = [0u8; 16];
        lb[..8].copy_from_slice(&aad_len.wrapping_mul(8).to_be_bytes());
        lb[8..].copy_from_slice(&ct_len.wrapping_mul(8).to_be_bytes());
        self.ghash_blocks(&mut s, &lb);
        // SAFETY: 16 bytes.
        unsafe { arm::rbit16(s.as_mut_ptr()) };
        let mut ek = self.j0;
        self.aes.encrypt_block(&mut ek);
        for (a, b) in s.iter_mut().zip(ek) {
            *a ^= b;
        }
        crate::zeroize(&mut ek);
        s
    }

    /// The full tag over `aad` and the ciphertext `ct` (read only: a decryption checks it before
    /// any plaintext exists).
    #[must_use]
    pub fn tag(&self, aad: &[u8], ct: &[u8]) -> [u8; 16] {
        let mut x = [0u8; 16];
        self.ghash_padded(&mut x, aad);
        self.ghash_padded(&mut x, ct);
        let t = self.finish(&x, aad.len() as u64, ct.len() as u64);
        crate::zeroize(&mut x);
        t
    }

    /// XORs the keystream into `data` in place, starting at payload block `first_block` (block
    /// 0 is counter inc32(J0)): encryption and decryption alike. `data` may end in a partial
    /// block.
    pub fn ctr(&self, first_block: u32, data: &mut [u8]) {
        let mut c = self.j0;
        let n = u32::from_be_bytes([c[12], c[13], c[14], c[15]])
            .wrapping_add(1)
            .wrapping_add(first_block);
        c[12..].copy_from_slice(&n.to_be_bytes());
        self.aes.ctr32(&mut c, data);
    }

    /// Encrypts `data` in place; returns the full 16-byte tag (the caller truncates).
    pub fn encrypt(&self, aad: &[u8], data: &mut [u8]) -> [u8; 16] {
        self.ctr(0, data);
        self.tag(aad, data)
    }
}

/// RFC 3394 key wrap: `plain` (a multiple of 8 bytes, >= 16) -> `out` (plain.len() + 8 bytes).
pub fn key_wrap(kek: &Aes, plain: &[u8], out: &mut [u8]) {
    let n = plain.len() / 8;
    debug_assert!(n >= 2 && plain.len().is_multiple_of(8) && out.len() == plain.len() + 8);
    out[..8].fill(0xa6);
    out[8..].copy_from_slice(plain);
    let mut b = [0u8; 16];
    for j in 0..6u64 {
        for i in 1..=n {
            b[..8].copy_from_slice(&out[..8]);
            b[8..].copy_from_slice(&out[i * 8..i * 8 + 8]);
            kek.encrypt_block(&mut b);
            let t = (n as u64) * j + i as u64;
            let a = u64::from_be_bytes(b[..8].try_into().unwrap_or_else(|_| unreachable!())) ^ t;
            out[..8].copy_from_slice(&a.to_be_bytes());
            out[i * 8..i * 8 + 8].copy_from_slice(&b[8..]);
        }
    }
    crate::zeroize(&mut b);
}

/// RFC 3394 key unwrap: `wrapped` (n+1 64-bit blocks, n >= 2) -> `out` (n*8 bytes). False when
/// the integrity check fails (`out` is wiped then).
pub fn key_unwrap(kek: &Aes, wrapped: &[u8], out: &mut [u8]) -> bool {
    let n = wrapped.len() / 8 - 1;
    debug_assert!(n >= 2 && wrapped.len().is_multiple_of(8) && out.len() == n * 8);
    let mut a = [0u8; 8];
    a.copy_from_slice(&wrapped[..8]);
    out.copy_from_slice(&wrapped[8..]);
    let mut b = [0u8; 16];
    for j in (0..6u64).rev() {
        for i in (1..=n).rev() {
            let t = (n as u64) * j + i as u64;
            let av = u64::from_be_bytes(a) ^ t;
            b[..8].copy_from_slice(&av.to_be_bytes());
            b[8..].copy_from_slice(&out[(i - 1) * 8..i * 8]);
            kek.decrypt_block(&mut b);
            a.copy_from_slice(&b[..8]);
            out[(i - 1) * 8..i * 8].copy_from_slice(&b[8..]);
        }
    }
    crate::zeroize(&mut b);
    let ok = crate::ct_eq(&a, &[0xa6; 8]);
    if !ok {
        crate::zeroize(out);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static EC_FACE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    }

    /// Runs `f` once per face this host can run: the aarch64 dispatch, and on an aarch64 host also the
    /// ARM64EC one (its kernels use v0-v15 only, so they run here too); `f` gets the face's name.
    fn each_face(mut f: impl FnMut(&str)) {
        f("own");
        #[cfg(target_arch = "aarch64")]
        on_ec_face(|| f("arm64ec"));
    }

    #[cfg(target_arch = "aarch64")]
    fn on_ec_face(f: impl FnOnce()) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                EC_FACE.with(|c| c.set(false));
            }
        }
        EC_FACE.with(|c| c.set(true));
        let _reset = Reset;
        f();
    }

    /// AES-128-GCM over 1 MB: CTR alone, GHASH alone, the whole encryption, and RustCrypto's aes-gcm
    /// for scale (MB/s).
    #[test]
    #[ignore = "a tool: cargo test --release -p vmmate-crypto gcm_speed -- --ignored --nocapture"]
    fn gcm_speed() {
        use aes_gcm::{AeadInPlace, KeyInit};
        let key = [7u8; 16];
        let nonce = [9u8; 12];
        let a = Aes::new(&key).unwrap();
        let g = Gcm::new(&a, &nonce).unwrap();
        let mut buf = vec![0x5au8; 1 << 20];
        let rate = |f: &mut dyn FnMut()| {
            let t = std::time::Instant::now();
            let mut n = 0u32;
            while t.elapsed().as_secs_f64() < 0.5 {
                f();
                n += 1;
            }
            f64::from(n) / t.elapsed().as_secs_f64()
        };
        let ctr = rate(&mut || g.ctr(0, &mut buf));
        let ghash = rate(&mut || {
            std::hint::black_box(g.tag(&[], &buf));
        });
        let enc = rate(&mut || {
            std::hint::black_box(g.encrypt(&[], &mut buf));
        });
        let rc = aes_gcm::Aes128Gcm::new_from_slice(&key).unwrap();
        let rcr = rate(&mut || {
            std::hint::black_box(
                rc.encrypt_in_place_detached((&nonce).into(), &[], &mut buf)
                    .unwrap(),
            );
        });
        println!(
            "gcm 1MB: ctr {ctr:.0} MB/s, ghash {ghash:.0} MB/s, encrypt {enc:.0} MB/s; RustCrypto aes-gcm {rcr:.0} MB/s"
        );
        let mut c = [0u8; 16];
        let mut x = [0u8; 16];
        // SAFETY: the 240-byte schedule, a counter block, 1 MB of whole groups; the 128-byte table.
        let ec_ctr = rate(&mut || unsafe {
            arm::aes_ctr32_4(
                a.ek.as_ptr(),
                a.rounds,
                c.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len() / 64,
            );
        });
        // SAFETY: as above.
        let ghash4 = rate(&mut || unsafe {
            arm::ghash4(
                x.as_mut_ptr(),
                g.htab.as_ptr(),
                buf.as_ptr(),
                buf.len() / 64,
            );
        });
        // SAFETY: as above.
        let ec_ghash = rate(&mut || unsafe {
            arm::ghash8_lean(x.as_mut_ptr(), &g.htab, buf.as_ptr(), buf.len() / 128);
        });
        let ec_enc = 1.0 / (1.0 / ec_ctr + 1.0 / ec_ghash);
        println!(
            "gcm 1MB, the ARM64EC kernels: ctr {ec_ctr:.0} MB/s, ghash8_lean {ec_ghash:.0} MB/s (ghash4 {ghash4:.0}), two passes {ec_enc:.0} MB/s"
        );
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn fips197_vectors() {
        let pt: [u8; 16] = unhex("00112233445566778899aabbccddeeff")
            .try_into()
            .unwrap();
        for (k, c) in [
            (
                "000102030405060708090a0b0c0d0e0f",
                "69c4e0d86a7b0430d8cdb78070b4c55a",
            ),
            (
                "000102030405060708090a0b0c0d0e0f1011121314151617",
                "dda97ca4864cdfe06eaf70a0ec0d7191",
            ),
            (
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
                "8ea2b7ca516745bfeafc49904b496089",
            ),
        ] {
            let a = Aes::new(&unhex(k)).unwrap();
            let mut b = pt;
            a.encrypt_block(&mut b);
            assert_eq!(b.to_vec(), unhex(c));
            a.decrypt_block(&mut b);
            assert_eq!(b, pt);
        }
        assert!(Aes::new(&[0; 20]).is_none());
    }

    #[test]
    fn modes_match_oracle() {
        use aes::cipher::{BlockEncrypt, KeyInit};
        let data: Vec<u8> = (0..16 * 21u32).map(|i| (i * 31 + 7) as u8).collect();
        for kl in [16usize, 24, 32] {
            let key: Vec<u8> = (0..kl as u8)
                .map(|i| i.wrapping_mul(13).wrapping_add(1))
                .collect();
            let a = Aes::new(&key).unwrap();
            let oracle_enc = |blk: &mut [u8; 16]| match kl {
                16 => aes::Aes128::new_from_slice(&key)
                    .unwrap()
                    .encrypt_block(blk.into()),
                24 => aes::Aes192::new_from_slice(&key)
                    .unwrap()
                    .encrypt_block(blk.into()),
                _ => aes::Aes256::new_from_slice(&key)
                    .unwrap()
                    .encrypt_block(blk.into()),
            };
            for nb in 0..=21 {
                let m = &data[..nb * 16];
                // ECB
                let mut e = m.to_vec();
                a.ecb_encrypt(&mut e);
                let mut want = m.to_vec();
                for c in want.as_chunks_mut::<16>().0 {
                    oracle_enc(c);
                }
                assert_eq!(e, want, "ecb k{kl} n{nb}");
                a.ecb_decrypt(&mut e);
                assert_eq!(e, m);
                // CBC
                let iv0 = [0x5au8; 16];
                let mut iv = iv0;
                let mut e = m.to_vec();
                a.cbc_encrypt(&mut iv, &mut e);
                let mut want = m.to_vec();
                let mut p = iv0;
                for c in want.as_chunks_mut::<16>().0 {
                    for (x, y) in c.iter_mut().zip(p) {
                        *x ^= y;
                    }
                    oracle_enc(c);
                    p.copy_from_slice(c);
                }
                assert_eq!(e, want, "cbc k{kl} n{nb}");
                assert_eq!(iv, p);
                let mut iv = iv0;
                a.cbc_decrypt(&mut iv, &mut e);
                assert_eq!(e, m, "cbc dec k{kl} n{nb}");
                assert_eq!(iv, p);
            }
            // CFB8 round trip and split invariance
            let mut iv = [3u8; 16];
            let mut e = data[..77].to_vec();
            a.cfb8(&mut iv, &mut e, true);
            let mut iv2 = [3u8; 16];
            let mut e2 = data[..77].to_vec();
            a.cfb8(&mut iv2, &mut e2[..30], true);
            a.cfb8(&mut iv2, &mut e2[30..], true);
            assert_eq!(e, e2);
            let mut iv = [3u8; 16];
            a.cfb8(&mut iv, &mut e, false);
            assert_eq!(e, &data[..77]);
        }
    }

    #[test]
    fn sp800_38a_cfb8_vector() {
        // SP 800-38A F.3.7 CFB8-AES128.Encrypt
        let a = Aes::new(&unhex("2b7e151628aed2a6abf7158809cf4f3c")).unwrap();
        let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
            .try_into()
            .unwrap();
        let mut d = unhex("6bc1bee22e409f96e93d7e117393172aae2d");
        a.cfb8(&mut iv, &mut d, true);
        assert_eq!(d, unhex("3b79424c9c0dd436bace9e0ed4586a4f32b9"));
    }

    #[test]
    fn gcm_matches_oracle_and_spec() {
        use aes_gcm::aead::{AeadInPlace, KeyInit};
        let data: Vec<u8> = (0..300u32).map(|i| (i * 5 + 1) as u8).collect();
        for kl in [16usize, 32] {
            let key: Vec<u8> = (0..kl as u8).collect();
            let a = Aes::new(&key).unwrap();
            let nonce = [9u8; 12];
            for len in [0usize, 1, 15, 16, 17, 63, 64, 65, 255, 300] {
                for alen in [0usize, 5, 16, 33] {
                    let mut ours = data[..len].to_vec();
                    let g = Gcm::new(&a, &nonce).unwrap();
                    let tag = g.encrypt(&data[..alen], &mut ours);
                    let mut theirs = data[..len].to_vec();
                    let t2 = if kl == 16 {
                        aes_gcm::Aes128Gcm::new_from_slice(&key)
                            .unwrap()
                            .encrypt_in_place_detached((&nonce).into(), &data[..alen], &mut theirs)
                            .unwrap()
                    } else {
                        aes_gcm::Aes256Gcm::new_from_slice(&key)
                            .unwrap()
                            .encrypt_in_place_detached((&nonce).into(), &data[..alen], &mut theirs)
                            .unwrap()
                    };
                    assert_eq!(ours, theirs, "gcm k{kl} len {len} aad {alen}");
                    assert_eq!(&tag[..], &t2[..]);
                    assert_eq!(g.tag(&data[..alen], &ours), tag);
                    g.ctr(0, &mut ours);
                    assert_eq!(&ours[..], &data[..len]);
                    // the same message in parts: whole blocks, then the rest
                    for cut in [0usize, 16, 48, 64, 256] {
                        if cut > len {
                            continue;
                        }
                        let mut parts = data[..len].to_vec();
                        let mut x = [0u8; 16];
                        g.ghash_update(&mut x, &data[..alen]);
                        let (a, b) = parts.split_at_mut(cut);
                        g.ctr(0, a);
                        g.ghash_update(&mut x, a);
                        g.ctr((cut / 16) as u32, b);
                        g.ghash_update(&mut x, b);
                        assert_eq!(parts, theirs, "parts at {cut}");
                        assert_eq!(g.finish(&x, alen as u64, len as u64), tag);
                    }
                }
            }
        }
        // GCM spec (McGrew/Viega) test case 6: 60-byte nonce
        let a = Aes::new(&unhex("feffe9928665731c6d6a8f9467308308")).unwrap();
        let iv = unhex(
            "9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b",
        );
        let mut p = unhex(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
        );
        let aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let g = Gcm::new(&a, &iv).unwrap();
        let t = g.encrypt(&aad, &mut p);
        assert_eq!(
            p,
            unhex(
                "8ce24998625615b603a033aca13fb894be9112a5c3a211a8ba262a3cca7e2ca701e4a9a4fba43c90ccdcb281d48c7c6fd62875d2aca417034c34aee5"
            )
        );
        assert_eq!(t.to_vec(), unhex("619cc5aefffe0bfa462af43c1699d050"));
        assert!(Gcm::new(&a, &[]).is_none());
        assert!(Gcm::with(&a, &[], |_| ()).is_none());
        let mut q = unhex(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
        );
        assert_eq!(Gcm::with(&a, &iv, |g| g.encrypt(&aad, &mut q)), Some(t));
        assert_eq!(p, q);
    }

    #[test]
    fn rfc3394_wrap() {
        let kek = Aes::new(&unhex("000102030405060708090A0B0C0D0E0F")).unwrap();
        let p = unhex("00112233445566778899AABBCCDDEEFF");
        let mut w = vec![0u8; 24];
        key_wrap(&kek, &p, &mut w);
        assert_eq!(w, unhex("1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5"));
        let mut u = vec![0u8; 16];
        assert!(key_unwrap(&kek, &w, &mut u));
        assert_eq!(u, p);
        w[3] ^= 1;
        assert!(!key_unwrap(&kek, &w, &mut u));
        assert!(u.iter().all(|&b| b == 0));
        let kek = Aes::new(&unhex(
            "000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F",
        ))
        .unwrap();
        let p = unhex("00112233445566778899AABBCCDDEEFF000102030405060708090A0B0C0D0E0F");
        let mut w = vec![0u8; 40];
        key_wrap(&kek, &p, &mut w);
        assert_eq!(
            w,
            unhex(
                "28C9F404C4B810F4CBCCB35CFB87F8263F5786E2D80ED326CBC7F0E71A99F43BFB988B9B7A02DD21"
            )
        );
    }

    #[test]
    fn ghash_kernels_match_blockwise() {
        // every block count 0..=40 (0-5 eight-block groups, a four-block group, single blocks) through
        // ghash_blocks, and on aarch64 the eight-block kernel alone over 1-3 groups, both from a nonzero
        // state, against the one-block kernel (REV-bc3k's multi-group check, applied from the start)
        for kl in [16usize, 24, 32] {
            let a = Aes::new(&vec![kl as u8; kl]).unwrap();
            let g = Gcm::new(&a, &[3u8; 12]).unwrap();
            let data: Vec<u8> = (0..40 * 16).map(|i| (i * 31 + kl) as u8).collect();
            let start: [u8; 16] = core::array::from_fn(|i| 0x40 + i as u8);
            let blockwise = |n: usize| {
                let mut x = start;
                for b in data[..n * 16].chunks(16) {
                    // SAFETY: 16-byte x and H, one block.
                    unsafe { arm::ghash(x.as_mut_ptr(), g.htab.as_ptr(), b.as_ptr(), 1) };
                }
                x
            };
            // through each face's dispatch (ARM64EC: ghash8_lean, ghash4, single blocks)
            each_face(|face| {
                for n in 0..=40 {
                    let mut x = start;
                    g.ghash_blocks(&mut x, &data[..n * 16]);
                    assert_eq!(x, blockwise(n), "{face} k{kl} {n} blocks");
                }
            });
            #[cfg(target_arch = "aarch64")]
            for groups in 1..=3 {
                let mut x = start;
                // SAFETY: 16-byte x, the 128-byte table, `groups` whole 128-byte groups.
                unsafe { arm::ghash8(x.as_mut_ptr(), &g.htab, data.as_ptr(), groups) };
                assert_eq!(x, blockwise(groups * 8), "ghash8 k{kl} {groups} groups");
            }
            // the ARM64EC face's kernels alone (the host runs them too): ghash4 over 1-10 groups and
            // ghash8_lean over 1-5, the X-dependent block last in each group
            for groups in 1..=10 {
                let mut x = start;
                // SAFETY: 16-byte x, the table (64 bytes read), `groups` whole 64-byte groups.
                unsafe { arm::ghash4(x.as_mut_ptr(), g.htab.as_ptr(), data.as_ptr(), groups) };
                assert_eq!(x, blockwise(groups * 4), "ghash4 k{kl} {groups} groups");
            }
            for groups in 1..=5 {
                let mut x = start;
                // SAFETY: 16-byte x, the 128-byte table, `groups` whole 128-byte groups.
                unsafe { arm::ghash8_lean(x.as_mut_ptr(), &g.htab, data.as_ptr(), groups) };
                assert_eq!(
                    x,
                    blockwise(groups * 8),
                    "ghash8_lean k{kl} {groups} groups"
                );
            }
        }
    }

    #[test]
    fn ctr32_wraps_and_matches_blockwise() {
        // every key size (10, 12, 14 rounds) through the 8-block kernel, the 4-block one and the tail
        for (kl, len) in [16usize, 24, 32]
            .into_iter()
            .flat_map(|k| [(k, 16 * 11 + 5), (k, 128 * 3 + 64 + 7), (k, 128)])
        {
            each_face(|_| ctr32_case(kl, len));
        }
    }

    fn ctr32_case(kl: usize, len: usize) {
        let a = Aes::new(&vec![7u8; kl]).unwrap();
        let mut start = [0x11u8; 16];
        start[12..].copy_from_slice(&0xffff_fffeu32.to_be_bytes());
        let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
        let mut got = data.clone();
        let mut c = start;
        a.ctr32(&mut c, &mut got);
        let mut want = data.clone();
        let mut c2 = start;
        for chunk in want.chunks_mut(16) {
            let mut ks = c2;
            a.encrypt_block(&mut ks);
            for (x, y) in chunk.iter_mut().zip(ks) {
                *x ^= y;
            }
            let n = u32::from_be_bytes([c2[12], c2[13], c2[14], c2[15]]).wrapping_add(1);
            c2[12..].copy_from_slice(&n.to_be_bytes());
        }
        assert_eq!(got, want, "k{kl} len {len}");
        assert_eq!(c, c2, "the counter after the call");
        assert_eq!(
            &c[..12],
            &start[..12],
            "inc32 leaves the first 12 bytes alone"
        );
        // the 4-block kernel alone (the ARM64EC face's whole CTR) over every whole 64-byte group,
        // from the same start, so the wrap and the loop back-edge run through it (REV-bc3k MEDIUM 1)
        let groups = len / 64;
        let mut got4 = data[..groups * 64].to_vec();
        let mut c4 = start;
        // SAFETY: the 240-byte schedule, the counter block, `groups` whole 64-byte groups.
        unsafe {
            arm::aes_ctr32_4(
                a.ek.as_ptr(),
                a.rounds,
                c4.as_mut_ptr(),
                got4.as_mut_ptr(),
                groups,
            );
        }
        assert_eq!(got4, want[..groups * 64], "4-block k{kl} len {len}");
        let mut c2 = start;
        let n =
            u32::from_be_bytes([c2[12], c2[13], c2[14], c2[15]]).wrapping_add(4 * groups as u32);
        c2[12..].copy_from_slice(&n.to_be_bytes());
        assert_eq!(c4, c2, "the counter after the 4-block kernel");
    }

    /// Throughput of the kernels on this host (`cargo test --release -p vmmate-crypto -- --ignored
    /// --nocapture kernel_throughput`); numbers only, no assertion.
    #[test]
    #[ignore = "a measurement, run by hand at low load"]
    fn kernel_throughput() {
        let a = Aes::new(&[3u8; 16]).unwrap();
        let mut buf = vec![0x5au8; 1 << 20];
        let run = |name: &str, f: &mut dyn FnMut()| {
            let t = std::time::Instant::now();
            let mut n = 0u32;
            while t.elapsed().as_secs_f64() < 0.5 {
                f();
                n += 1;
            }
            println!(
                "{name:12} {:8.0} MB/s",
                f64::from(n) / t.elapsed().as_secs_f64()
            );
        };
        run("ecb enc", &mut || a.ecb_encrypt(&mut buf));
        run("cbc enc", &mut || a.cbc_encrypt(&mut [0; 16], &mut buf));
        run("cbc dec", &mut || a.cbc_decrypt(&mut [0; 16], &mut buf));
        run("ctr", &mut || a.ctr32(&mut [0; 16], &mut buf));
        let g = Gcm::new(&a, &[1; 12]).unwrap();
        run("gcm enc", &mut || {
            let _ = g.encrypt(&[], &mut buf);
        });
        run("ghash", &mut || {
            let mut x = [0u8; 16];
            g.ghash_blocks(&mut x, &buf);
        });
    }

    /// One GCM known answer through every face this host runs: encryption (ciphertext and the tag cut to
    /// `tag.len()`) and decryption (CTR back, tag over the ciphertext). `valid` false: the stored pair
    /// must not be what ours makes (a forged or altered tag or ciphertext).
    #[expect(clippy::too_many_arguments, reason = "the fields of one stored vector")]
    fn gcm_kat(
        what: &str,
        key: &[u8],
        iv: &[u8],
        aad: &[u8],
        msg: &[u8],
        ct: &[u8],
        tag: &[u8],
        valid: bool,
    ) {
        let a = Aes::new(key).unwrap();
        each_face(|face| {
            let Some(g) = Gcm::new(&a, iv) else {
                assert!(!valid, "{face} {what}: an empty nonce");
                return;
            };
            let mut ours = msg.to_vec();
            let t = g.encrypt(aad, &mut ours);
            if !valid {
                assert!(
                    ours != ct || t[..tag.len()] != *tag,
                    "{face} {what}: an invalid vector matches"
                );
                return;
            }
            assert_eq!(ours, ct, "{face} {what}: ciphertext");
            assert_eq!(&t[..tag.len()], tag, "{face} {what}: tag");
            let mut back = ct.to_vec();
            assert_eq!(
                &g.tag(aad, &back)[..tag.len()],
                tag,
                "{face} {what}: tag over the ciphertext"
            );
            g.ctr(0, &mut back);
            assert_eq!(back, msg, "{face} {what}: decryption");
        });
    }

    fn vectors(path: &[&str]) -> serde_json::Value {
        let p: std::path::PathBuf = [env!("CARGO_MANIFEST_DIR")].iter().chain(path).collect();
        serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap()
    }

    #[test]
    fn gcm_wycheproof() {
        // Project Wycheproof aes_gcm_test.json (tests/wycheproof/SOURCE.txt): every case, the long ones
        // (48 valid with 128-513 bytes of message or AAD, the three key sizes) through ghash8/ghash8_lean, ghash4 and
        // single blocks on both faces
        let j = vectors(&["tests", "wycheproof", "aes_gcm_test.json"]);
        let mut n = (0, 0, 0);
        for grp in j["testGroups"].as_array().unwrap() {
            for t in grp["tests"].as_array().unwrap() {
                let h = |k: &str| unhex(t[k].as_str().unwrap());
                let (msg, aad) = (h("msg"), h("aad"));
                let valid = t["result"] != "invalid";
                let what = format!("tcId {}", t["tcId"]);
                gcm_kat(
                    &what,
                    &h("key"),
                    &h("iv"),
                    &aad,
                    &msg,
                    &h("ct"),
                    &h("tag"),
                    valid,
                );
                n.0 += 1;
                n.1 += usize::from(valid);
                n.2 += usize::from(valid && (msg.len() >= 128 || aad.len() >= 128));
            }
        }
        assert!(n.0 >= 316 && n.2 >= 48, "cases, valid, long valid: {n:?}");
    }

    #[test]
    fn gcm_long_openssl() {
        // tests/gcm_long_openssl.json: generated once with OpenSSL 3.0.13 (python cryptography 41.0.7,
        // AESGCM.encrypt) for the lengths Wycheproof lacks: 128, 192, 208, 272 and 1040 bytes (8, 8+4,
        // 8+4+1, 16+1 and 65 blocks) with 0, 20 and 200 bytes of AAD, keys of 16, 24 and 32 bytes
        let j = vectors(&["tests", "gcm_long_openssl.json"]);
        let tests = j["tests"].as_array().unwrap();
        assert_eq!(tests.len(), 45);
        for (i, t) in tests.iter().enumerate() {
            let h = |k: &str| unhex(t[k].as_str().unwrap());
            let what = format!("openssl {i} k{} len {}", h("key").len(), h("msg").len());
            gcm_kat(
                &what,
                &h("key"),
                &h("iv"),
                &h("aad"),
                &h("msg"),
                &h("ct"),
                &h("tag"),
                true,
            );
        }
    }
}
