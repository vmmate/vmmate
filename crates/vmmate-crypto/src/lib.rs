// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! vmmate's cryptographic primitives (docs/designs/crypto-bcrypt.md).
//!
//! - [`hash`]: MD5, SHA-1, SHA-256, SHA-384, SHA-512 ([`hash::Hasher`]); SHA on the ARMv8 SHA1/SHA256/
//!   SHA512 instructions on aarch64 and ARM64EC (every Apple Silicon core has them), portable Rust
//!   elsewhere (the i386 face, translated by the x86 emulator).
//! - [`hmac`]: HMAC (RFC 2104) with precomputed inner/outer states, PBKDF2 (RFC 8018) at two
//!   compressions per iteration.
//! - [`aes`] (aarch64/ARM64EC only): AES-128/192/256 on AESE/AESMC/AESD/AESIMC; ECB, CBC, CFB8, CTR,
//!   GCM (PMULL GHASH), RFC 3394 key wrap.
//! - [`rsa`], [`ecdsa`] (portable, public keys only): RSA PKCS#1 v1.5 / PSS and ECDSA P-256/P-384
//!   signature verification on [`bn`]'s Montgomery arithmetic (not constant time: public inputs).
//!
//! The kernels are inline asm, not `core::arch` intrinsics: stable Rust has no
//! `core::arch::arm64ec`, and the ARM64EC face (x64 apps) is the one that matters most. They use
//! only v0-v15, the vector registers ARM64EC allows.
//!
//! Security: tag and padding checks are constant time ([`ct_eq`]); key material is wiped with
//! [`zeroize`] (volatile writes and a fence the optimiser cannot drop); [`Dit`] sets PSTATE.DIT
//! (data-independent timing, FEAT_DIT) for the duration of an operation on secrets.

pub mod bn;
pub mod ecdsa;
pub mod hash;
pub mod hmac;
pub mod rsa;
#[cfg(test)]
mod verify_tests;

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
mod arm;

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
pub mod aes;

/// Overwrites `buf` with zeros in a way the compiler keeps (the memory may be freed right after).
pub fn zeroize(buf: &mut [u8]) {
    // eight bytes per volatile store (a byte loop costs as much as a short hash)
    let (words, rest) = buf.as_chunks_mut::<8>();
    for w in words {
        // SAFETY: a valid, exclusive reference to 8 bytes (an array of u8 has alignment 1).
        unsafe { core::ptr::write_volatile(w, [0; 8]) };
    }
    for b in rest {
        // SAFETY: a valid, aligned, exclusive reference.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// [`zeroize`] for word arrays (hash states, round keys kept as words).
pub fn zeroize_words<T: Copy + Default>(buf: &mut [T]) {
    for w in buf.iter_mut() {
        // SAFETY: a valid, aligned, exclusive reference.
        unsafe { core::ptr::write_volatile(w, T::default()) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Constant-time equality of two byte strings of the same length (false for different lengths;
/// the lengths themselves are public). No early exit on the first difference.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b) {
        d |= x ^ y;
    }
    // keep the optimiser from turning the fold back into a short-circuit compare
    core::hint::black_box(d) == 0
}

/// PSTATE.DIT on for this guard's lifetime (restored on drop). FEAT_DIT makes the timing of data
/// processing instructions independent of their operands (Arm's guidance for crypto code). On M3
/// and later DIT also turns off the data-memory-dependent prefetcher (the GoFetch leak); on M1/M2
/// it does not, so there GoFetch is NOT mitigated by this guard (the paper's options for those
/// chips, blinding or pinning crypto to the E cores, are not in place here). A no-op off
/// aarch64/ARM64EC.
///
/// The guard restores DIT on drop only: with panic=abort a foreign (SEH) unwind through the
/// guard's frame skips the drop and leaves DIT set (timing only, never a wrong result), so callers
/// touch app buffers before they take it (`vmmate-bcrypt`'s `probe`).
pub struct Dit {
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    prev: u64,
}

impl Dit {
    #[must_use]
    #[inline]
    pub fn on() -> Self {
        #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
        {
            let prev = arm::dit_get();
            if prev == 0 {
                arm::dit_set(1);
            }
            Self { prev }
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
        Self {}
    }

    /// Whether DIT is on now (tests).
    #[must_use]
    pub fn active() -> bool {
        #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
        {
            arm::dit_get() != 0
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
        false
    }
}

impl Drop for Dit {
    #[inline]
    fn drop(&mut self) {
        #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
        if self.prev == 0 {
            arm::dit_set(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_basic() {
        assert!(ct_eq(b"", b""));
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn zeroize_clears() {
        let mut k = [0xa5u8; 37];
        zeroize(&mut k);
        assert!(k.iter().all(|&b| b == 0));
        let mut w = [7u64; 5];
        zeroize_words(&mut w);
        assert_eq!(w, [0; 5]);
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    #[test]
    fn dit_guard_sets_and_restores() {
        let before = Dit::active();
        {
            let _g = Dit::on();
            assert!(Dit::active());
            {
                let _h = Dit::on();
                assert!(Dit::active());
            }
            assert!(
                Dit::active(),
                "an inner guard must not clear the outer one's DIT"
            );
        }
        assert_eq!(Dit::active(), before);
    }
}
