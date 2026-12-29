// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bcrypt/LICENSE)
//! Asymmetric public keys (docs/designs/crypto-bcrypt.md §8): RSAPUBLICBLOB,
//! ECCPUBLICBLOB and PUBLICBLOB imports on our RSA, RSA_SIGN, ECDSA_P256 and ECDSA_P384 handles
//! become [`PubKeyObj`]s, and `BCryptVerifySignature` on them runs vmmate-crypto's RSA PKCS#1 v1.5 /
//! PSS and ECDSA. Everything else on those algorithms and keys is Wine's: private blobs and keys we
//! do not serve fast are imported by Wine through the shadow algorithm; other calls on a key of
//! ours go to a Wine key imported from the same blob (its "shadow", made on first need).
//!
//! Status codes follow Wine's `BCryptImportKeyPair` / `key_asymmetric_verify` (its tests are the
//! oracle). Hardening on top: blob sizes are summed in 64 bits (Wine's ULONG sum can wrap and make
//! it read past the blob), app buffers are copied once before use (no double fetch) and only as
//! far as the key needs them.

#![allow(
    clippy::too_many_arguments,
    clippy::not_unsafe_ptr_arg_deref,
    reason = "bcrypt's signatures; every pointer is checked before use"
)]

use crate::imp::{
    STATUS_INVALID_PARAMETER, STATUS_NOT_IMPLEMENTED, STATUS_NOT_SUPPORTED, STATUS_SUCCESS,
};
use crate::obj::{self, Handle, Kind, PubKey, PubKeyObj};
use crate::sys;
use core::ffi::c_void;
use core::ptr;
use std::sync::atomic::Ordering;
use vmmate_crypto::ecdsa::{self, CurveId};
use vmmate_crypto::hash;
use vmmate_crypto::rsa;

pub const STATUS_INVALID_SIGNATURE: i32 = 0xC000_A000_u32 as i32;
pub const NTE_BAD_DATA: i32 = 0x8009_0005_u32 as i32;

const RSAPUBLIC_MAGIC: u32 = 0x3141_5352;
const ECDSA_PUBLIC_P256_MAGIC: u32 = 0x3153_4345;
const ECDSA_PUBLIC_P384_MAGIC: u32 = 0x3353_4345;
const ECDH_PUBLIC_P256_MAGIC: u32 = 0x314B_4345;
const ECDH_PUBLIC_P384_MAGIC: u32 = 0x334B_4345;
const ECDH_PUBLIC_P521_MAGIC: u32 = 0x354B_4345;
const ECDSA_PUBLIC_P521_MAGIC: u32 = 0x3553_4345;
const PAD_PKCS1: u32 = 2;
const PAD_PSS: u32 = 8;
/// BCRYPT_RSAKEY_BLOB: Magic, BitLength, cbPublicExp, cbModulus, cbPrime1, cbPrime2
const RSA_HEADER: usize = 24;
/// BCRYPT_ECCKEY_BLOB: dwMagic, cbKey
const ECC_HEADER: usize = 8;

type ImportPairFn =
    unsafe extern "system" fn(usize, usize, *const u16, *mut usize, *mut u8, u32, u32) -> i32;
type DestroyFn = unsafe extern "system" fn(usize) -> i32;

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Our public key behind a handle, if it is one.
///
/// # Safety
/// As [`obj::classify`].
pub unsafe fn pub_of<'a>(h: usize) -> Option<&'a PubKeyObj> {
    // SAFETY: the caller's handle; a live object of ours.
    match unsafe { obj::classify(h) } {
        // SAFETY: our live object (its magic is set until destroyed).
        Handle::PubKey(p) => Some(unsafe { &*p }),
        _ => None,
    }
}

/// Wine's key standing in for `k`: imported from the same blob through Wine's pseudo-handle on
/// first need (a pseudo-handle has no lifetime, so the shadow does not depend on the algorithm
/// handle the app may close first).
pub fn shadow(k: &PubKeyObj) -> Option<usize> {
    let s = k.shadow.load(Ordering::Acquire);
    if s != 0 {
        return Some(s);
    }
    // SAFETY: Wine's export with this signature.
    let import = unsafe { sys::wine::<ImportPairFn>("BCryptImportKeyPair") }?;
    let alg = k.kind.pseudo_handle()?;
    let ty = wide_z(k.blob_type);
    let mut h = 0usize;
    // SAFETY: Wine reads the blob (public data; the pointer is PUCHAR but never written).
    let r = unsafe {
        import(
            alg,
            0,
            ty.as_ptr(),
            &mut h,
            k.blob.as_ptr().cast_mut(),
            k.blob.len() as u32,
            0,
        )
    };
    if r != STATUS_SUCCESS || h == 0 {
        return None;
    }
    match k
        .shadow
        .compare_exchange(0, h, Ordering::AcqRel, Ordering::Acquire)
    {
        Ok(_) => Some(h),
        Err(other) => {
            wine_destroy(h);
            Some(other)
        }
    }
}

fn wine_destroy(h: usize) {
    // SAFETY: Wine's export, on a key Wine made for us.
    if let Some(d) = unsafe { sys::wine::<DestroyFn>("BCryptDestroyKey") } {
        // SAFETY: as above.
        let _ = unsafe { d(h) };
    }
}

/// The handle Wine understands for `h`: a public key of ours -> its shadow (None when Wine cannot
/// make one), anything else unchanged.
///
/// # Safety
/// As [`obj::classify`].
pub unsafe fn wine_key(h: usize) -> Option<usize> {
    // SAFETY: the caller's handle.
    match unsafe { pub_of(h) } {
        Some(k) => shadow(k),
        None => Some(h),
    }
}

/// BCryptDestroyKey on one of ours: its shadow first, then the object.
///
/// # Safety
/// `p` is a live object of ours that the caller gives up.
pub unsafe fn destroy(p: *const PubKeyObj) {
    // SAFETY: the caller's live object.
    let s = unsafe { (*p).shadow.swap(0, Ordering::AcqRel) };
    if s != 0 {
        wine_destroy(s);
    }
    // SAFETY: made by Box::into_raw in import; the caller gives it up.
    unsafe { obj::destroy(p.cast_mut()) };
}

fn read_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Copies `n` bytes of the caller's buffer.
///
/// # Safety
/// `p` holds `n` readable bytes.
unsafe fn copy_in(p: *const u8, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    // SAFETY: the caller's contract; `v` holds n bytes.
    unsafe { ptr::copy_nonoverlapping(p, v.as_mut_ptr(), n) };
    v
}

enum BlobKind {
    Rsa,
    Ecc,
}

/// `BCryptImportKeyPair` of a public blob on one of our asymmetric algorithms. None: not a blob we
/// serve, so the caller hands the call to Wine's import (which then answers exactly as before,
/// errors included).
///
/// # Safety
/// `ty` is null or NUL-terminated; `input` holds `input_len` bytes; `ret` is writable (non-null,
/// checked by the caller).
pub unsafe fn import_public(
    kind: Kind,
    ty: *const u16,
    ret: *mut usize,
    input: *const u8,
    input_len: u32,
) -> Option<i32> {
    if ty.is_null() || input.is_null() {
        return None;
    }
    let len = input_len as usize;
    // SAFETY: the caller's string.
    let t = unsafe { crate::imp::wstr(ty) }?;
    let bk = if obj::eq_wide("RSAPUBLICBLOB", t) {
        BlobKind::Rsa
    } else if obj::eq_wide("ECCPUBLICBLOB", t) {
        BlobKind::Ecc
    } else if obj::eq_wide("PUBLICBLOB", t) {
        if len < 4 {
            return None;
        }
        // SAFETY: at least 4 readable bytes.
        let m = read_u32(&unsafe { copy_in(input, 4) }, 0);
        match m {
            RSAPUBLIC_MAGIC => BlobKind::Rsa,
            ECDSA_PUBLIC_P256_MAGIC
            | ECDSA_PUBLIC_P384_MAGIC
            | ECDSA_PUBLIC_P521_MAGIC
            | ECDH_PUBLIC_P256_MAGIC
            | ECDH_PUBLIC_P384_MAGIC
            | ECDH_PUBLIC_P521_MAGIC => BlobKind::Ecc,
            _ => return None,
        }
    } else {
        return None;
    };
    let (key, strength, blob, blob_type) = match bk {
        BlobKind::Rsa => {
            if !matches!(kind, Kind::Rsa | Kind::RsaSign) || len < RSA_HEADER {
                return None;
            }
            // SAFETY: at least the header is readable.
            let h = unsafe { copy_in(input, RSA_HEADER) };
            if read_u32(&h, 0) != RSAPUBLIC_MAGIC {
                return None;
            }
            let (exp, modl) = (read_u32(&h, 8) as usize, read_u32(&h, 12) as usize);
            // 64-bit sum: Wine's ULONG sum can wrap to the input length and read past the blob
            if (RSA_HEADER as u64) + exp as u64 + modl as u64 != u64::from(input_len) {
                return Some(NTE_BAD_DATA);
            }
            if modl > rsa::MAX_BITS / 8 + 64 || exp > 64 {
                return None;
            }
            // SAFETY: `len` = header + exp + mod readable bytes (just checked against input_len).
            let b = unsafe { copy_in(input, len) };
            let e = &b[RSA_HEADER..RSA_HEADER + exp];
            let n = &b[RSA_HEADER + exp..];
            let pk = rsa::PublicKey::new(n, e).ok()?;
            (PubKey::Rsa(pk), read_u32(&b, 4), b, "RSAPUBLICBLOB")
        }
        BlobKind::Ecc => {
            let (id, magic) = match kind {
                Kind::EcdsaP256 => (CurveId::P256, ECDSA_PUBLIC_P256_MAGIC),
                Kind::EcdsaP384 => (CurveId::P384, ECDSA_PUBLIC_P384_MAGIC),
                _ => return None,
            };
            if len < ECC_HEADER {
                return None;
            }
            // SAFETY: at least the header is readable.
            let h = unsafe { copy_in(input, ECC_HEADER) };
            let cb = id.bytes();
            if read_u32(&h, 0) != magic
                || read_u32(&h, 4) as usize != cb
                || len < ECC_HEADER + 2 * cb
            {
                return None;
            }
            // SAFETY: header + 2 coordinates readable (checked); the rest of a longer blob is
            // not ours to read (Wine ignores it too).
            let b = unsafe { copy_in(input, ECC_HEADER + 2 * cb) };
            let pk =
                ecdsa::PublicKey::new(id, &b[ECC_HEADER..ECC_HEADER + cb], &b[ECC_HEADER + cb..]);
            (PubKey::Ec(pk), id.bits(), b, "ECCPUBLICBLOB")
        }
    };
    let o = PubKeyObj::new(kind, key, strength, blob.into_boxed_slice(), blob_type);
    // SAFETY: the caller's out pointer (checked non-null).
    unsafe { ret.write_unaligned(Box::into_raw(o) as usize) };
    Some(STATUS_SUCCESS)
}

/// A padding struct's hash name (`pszAlgId`, the first member of both PKCS1 and PSS infos).
enum HashName {
    Null,
    Ours(hash::Alg),
    /// MD2: Wine has it, we do not
    Md2,
    Unknown,
}

/// # Safety
/// `p` is null or a NUL-terminated string.
unsafe fn hash_name(p: *const u16) -> HashName {
    if p.is_null() {
        return HashName::Null;
    }
    // SAFETY: the caller's string.
    let Some(w) = (unsafe { crate::imp::wstr(p) }) else {
        return HashName::Unknown;
    };
    for (n, a) in [
        ("SHA1", hash::Alg::Sha1),
        ("SHA256", hash::Alg::Sha256),
        ("SHA384", hash::Alg::Sha384),
        ("SHA512", hash::Alg::Sha512),
        ("MD5", hash::Alg::Md5),
    ] {
        if obj::eq_wide(n, w) {
            return HashName::Ours(a);
        }
    }
    if obj::eq_wide("MD2", w) {
        HashName::Md2
    } else {
        HashName::Unknown
    }
}

/// What a verification on one of our keys decides: an answer, or Wine's (the shadow) for what
/// only Wine implements.
enum Verdict {
    Status(i32),
    Wine,
}

fn verdict(ok: bool) -> Verdict {
    Verdict::Status(if ok {
        STATUS_SUCCESS
    } else {
        STATUS_INVALID_SIGNATURE
    })
}

type VerifyFn =
    unsafe extern "system" fn(usize, *mut c_void, *mut u8, u32, *mut u8, u32, u32) -> i32;

/// `BCryptVerifySignature` on one of our public keys.
///
/// # Safety
/// The caller's pointers, as for the export (`hash`/`sig` hold their lengths, `padding` is null or
/// the padding info the flags name).
pub unsafe fn verify(
    k: &PubKeyObj,
    padding: *mut c_void,
    hash: *mut u8,
    hash_len: u32,
    sig: *mut u8,
    sig_len: u32,
    flags: u32,
) -> i32 {
    if hash.is_null() || hash_len == 0 || sig.is_null() || sig_len == 0 {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: the caller's buffers.
    let v = unsafe {
        decide(
            k,
            padding,
            hash,
            hash_len as usize,
            sig,
            sig_len as usize,
            flags,
        )
    };
    match v {
        Verdict::Status(s) => s,
        Verdict::Wine => {
            // SAFETY: Wine's export with this signature.
            let (Some(w), Some(f)) = (shadow(k), unsafe {
                sys::wine::<VerifyFn>("BCryptVerifySignature")
            }) else {
                return STATUS_NOT_IMPLEMENTED;
            };
            // SAFETY: the caller's arguments with the stand-in key.
            unsafe { f(w, padding, hash, hash_len, sig, sig_len, flags) }
        }
    }
}

/// # Safety
/// As [`verify`]; `hash` and `sig` are non-null.
unsafe fn decide(
    k: &PubKeyObj,
    padding: *mut c_void,
    hash: *const u8,
    hash_len: usize,
    sig: *const u8,
    sig_len: usize,
    flags: u32,
) -> Verdict {
    match &k.key {
        PubKey::Ec(pk) => {
            // Wine and Windows' SymCrypt (SymCryptEcDsaVerify): flags ignored; the signature is two
            // halves r || s of any length (an odd last byte unused), each < n. A longer, zero-led
            // r || s is the same pair of integers (no forgery); the crate's strict
            // `verify_p1363` (2 * cbKey only) is what the Wycheproof run checks.
            let half = sig_len / 2;
            if half == 0 || half > 1024 {
                return verdict(false);
            }
            // bits2int reads at most the order's length of the hash
            let hn = hash_len.min(pk.curve().bytes());
            // SAFETY: the caller's buffers, copied once (hn <= hash_len, 2*half <= sig_len).
            let (h, s) = unsafe { (copy_in(hash, hn), copy_in(sig, 2 * half)) };
            verdict(pk.verify(&h, &s[..half], &s[half..]))
        }
        PubKey::Rsa(pk) => {
            let (pss, alg_p, salt) = if flags & PAD_PKCS1 != 0 {
                if padding.is_null() {
                    return Verdict::Status(STATUS_INVALID_PARAMETER);
                }
                // SAFETY: BCRYPT_PKCS1_PADDING_INFO { LPCWSTR pszAlgId }.
                (
                    false,
                    unsafe { padding.cast::<*const u16>().read_unaligned() },
                    0,
                )
            } else if flags & PAD_PSS != 0 {
                if padding.is_null() {
                    return Verdict::Status(STATUS_INVALID_PARAMETER);
                }
                // SAFETY: BCRYPT_PSS_PADDING_INFO { LPCWSTR pszAlgId; ULONG cbSalt }.
                let (a, s) = unsafe {
                    (
                        padding.cast::<*const u16>().read_unaligned(),
                        padding
                            .cast::<u8>()
                            .add(size_of::<usize>())
                            .cast::<u32>()
                            .read_unaligned(),
                    )
                };
                (true, a, s as usize)
            } else {
                return Verdict::Status(STATUS_INVALID_PARAMETER);
            };
            // SAFETY: the caller's string.
            let name = unsafe { hash_name(alg_p) };
            let alg = match (pss, name) {
                (_, HashName::Md2) => return Verdict::Wine,
                (_, HashName::Unknown) => return Verdict::Status(STATUS_NOT_SUPPORTED),
                (true, HashName::Null) => return verdict(false),
                (false, HashName::Null) => None,
                (_, HashName::Ours(a)) => Some(a),
            };
            // Signature length as Windows' SymCrypt (SymCryptRsaPkcs1Verify / SymCryptRsaPssVerify:
            // cbSignature <= the modulus length, a shorter one is the same integer with its leading
            // zero bytes left out; no forgery follows, the value is still checked < n). Wine
            // (GnuTLS) wants exactly k bytes. Longer: INVALID_SIGNATURE, as Wine.
            if sig_len > pk.len() || hash_len > pk.len() {
                return verdict(false);
            }
            // SAFETY: the caller's buffers (lengths bounded by the modulus length).
            let (h, s) = unsafe { (copy_in(hash, hash_len), copy_in(sig, sig_len)) };
            let s = if s.len() < pk.len() {
                let mut full = vec![0u8; pk.len() - s.len()];
                full.extend_from_slice(&s);
                full
            } else {
                s
            };
            verdict(match (pss, alg) {
                (true, Some(a)) => pk.verify_pss(a, &h, &s, salt),
                _ => pk.verify_pkcs1(alg, &h, &s),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn import(kind: Kind, ty: &str, blob: &[u8]) -> (Option<i32>, usize) {
        let t = wide_z(ty);
        let mut h = 0usize;
        // SAFETY: test buffers.
        let r =
            unsafe { import_public(kind, t.as_ptr(), &mut h, blob.as_ptr(), blob.len() as u32) };
        (r, h)
    }

    fn rsa_blob(n: &[u8], e: &[u8], bits: u32) -> Vec<u8> {
        let mut b = Vec::new();
        for v in [RSAPUBLIC_MAGIC, bits, e.len() as u32, n.len() as u32, 0, 0] {
            b.extend(v.to_le_bytes());
        }
        b.extend(e);
        b.extend(n);
        b
    }

    #[test]
    fn rsa_blob_rules() {
        let n = vec![0xc3u8; 256];
        let e = [1u8, 0, 1];
        let b = rsa_blob(&n, &e, 2048);
        let (r, h) = import(Kind::Rsa, "RSAPUBLICBLOB", &b);
        assert_eq!(r, Some(STATUS_SUCCESS));
        // SAFETY: the handle just made.
        let k = unsafe { pub_of(h) }.unwrap();
        assert_eq!(k.strength, 2048);
        assert_eq!(&*k.blob, &b[..]);
        // SAFETY: ours, given up.
        unsafe { destroy(k) };
        // SAFETY: the stale handle's memory is freed; classify must not be called on it, so
        // only check a fresh one below.
        let (r, h) = import(Kind::RsaSign, "PUBLICBLOB", &b);
        assert_eq!(r, Some(STATUS_SUCCESS));
        // SAFETY: as above.
        unsafe { destroy(pub_of(h).unwrap()) };
        // size mismatch (and a ULONG-wrapping exponent length) -> NTE_BAD_DATA, never a read
        let mut bad = b.clone();
        bad.pop();
        assert_eq!(
            import(Kind::Rsa, "RSAPUBLICBLOB", &bad).0,
            Some(NTE_BAD_DATA)
        );
        let mut wrap = b.clone();
        let exp = (u32::MAX - 256 + 1 + 3).to_le_bytes(); // 24 + exp + 256 wraps to 24 + 3
        wrap[8..12].copy_from_slice(&exp);
        wrap.truncate(24 + 3);
        assert_eq!(
            import(Kind::Rsa, "RSAPUBLICBLOB", &wrap).0,
            Some(NTE_BAD_DATA)
        );
        // not ours to serve: Wine decides (None)
        assert_eq!(import(Kind::EcdsaP256, "RSAPUBLICBLOB", &b).0, None);
        assert_eq!(import(Kind::Rsa, "RSAPUBLICBLOB", &b[..20]).0, None);
        assert_eq!(import(Kind::Rsa, "RSAPRIVATEBLOB", &b).0, None);
        let even = rsa_blob(&[0xc2u8; 256], &e, 2048);
        assert_eq!(import(Kind::Rsa, "RSAPUBLICBLOB", &even).0, None);
        let mut m = b.clone();
        m[0] ^= 1;
        assert_eq!(import(Kind::Rsa, "RSAPUBLICBLOB", &m).0, None);
    }

    /// Signature lengths as SymCrypt: a valid signature with its leading zero bytes left out
    /// verifies, one longer than k does not (Wycheproof rsa_signature_2048_sha256 #258, e = 3,
    /// "small signature": 185 leading zero bytes).
    #[test]
    fn rsa_short_signature_as_symcrypt() {
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        };
        let n = hex(concat!(
            "90a5d7aba2c8dc828e616fc1fc45c7c52130c8589dcbe2913da187572f6c23217b89a5186b6f90cbe053abfb0885a91f",
            "141dbe106ce6ad303904a5941df26ced10478cb56a7bd6cf1313c4966d9cf7c4509d9dc63566aa323e110af219f3398c",
            "04e79bb486de8703793473136f5c9051af24bd2c0208ea1bf9321a3e8f24af00aaca1216842eab248d58cf46ac786c49",
            "fd3ca8557e9b53993a4b9718cdc5c474bf1cfe58c07ad97b2c5acb7d86accc0fc7bed147adb2e77b8697d80150948117",
            "714b806ff76f9d88147d84e93987b724bf4870429e85a7a7b51486a78d8a88f1688f60e215d43d06221e2b993b5c12a6",
            "07b80e9e0122472b29945f76b55737c1"
        ));
        assert_eq!(n.len(), 256);
        let tail = hex(concat!(
            "0989e7ff72e67e680bd21d5f966e4ad8a48c3592dbacc4a2f035b4ef4d17a2f25f8a9fef7e78eb99d76d68629ed02d67",
            "c43c4b7ec8c3badc32e3d0a524c326537739b0fde156723b27c23ae2b09895e470c64d700f5c"
        ));
        let mut full = vec![0u8; 256 - tail.len()];
        full.extend_from_slice(&tail);
        let b = rsa_blob(&n, &[3], 2048);
        let (r, h) = import(Kind::Rsa, "RSAPUBLICBLOB", &b);
        assert_eq!(r, Some(STATUS_SUCCESS));
        // SAFETY: the handle just made.
        let k = unsafe { pub_of(h) }.unwrap();
        let hash = vmmate_crypto::hash::Hasher::digest(vmmate_crypto::hash::Alg::Sha256, b"3670");
        let alg = wide_z("SHA256");
        let pad: *const u16 = alg.as_ptr();
        let padp = (&raw const pad).cast_mut().cast::<c_void>();
        let run = |sig: &[u8]| {
            let mut sig = sig.to_vec();
            let mut hh = hash[..32].to_vec();
            // SAFETY: test buffers; BCRYPT_PKCS1_PADDING_INFO is one pointer.
            unsafe {
                verify(
                    k,
                    padp,
                    hh.as_mut_ptr(),
                    32,
                    sig.as_mut_ptr(),
                    sig.len() as u32,
                    PAD_PKCS1,
                )
            }
        };
        assert_eq!(run(&full), STATUS_SUCCESS);
        for cut in [1, 2, 100, 256 - tail.len()] {
            assert_eq!(
                run(&full[cut..]),
                STATUS_SUCCESS,
                "{cut} leading zeros left out"
            );
        }
        let mut longer = vec![0u8];
        longer.extend_from_slice(&full);
        assert_eq!(run(&longer), STATUS_INVALID_SIGNATURE, "k + 1 bytes");
        assert_eq!(run(&full[..255]), STATUS_INVALID_SIGNATURE, "the tail cut");
        let mut bad = full.clone();
        bad[255] ^= 1;
        assert_eq!(run(&bad[1..]), STATUS_INVALID_SIGNATURE);
        // SAFETY: ours, given up.
        unsafe { destroy(k) };
    }

    /// Wycheproof RSA PKCS#1 v1.5 and PSS vectors (vendored in vmmate-crypto, one copy) through
    /// this face: `import_public` (RSAPUBLICBLOB) + `verify` with the padding structs, i.e. the
    /// SymCrypt length rule (cbSignature <= k) rather than the crate's strict k bytes. Every valid
    /// vector verifies as given and with its leading zero bytes left out (the same integer); every
    /// invalid one fails, except those listed in [`SHORT_FORM_ACCEPTED`]. Returns the tally.
    fn wycheproof_rsa_bcrypt(files: &[&str], pss: bool) -> (usize, usize, usize, usize) {
        use serde_json::Value;
        let hexd = |s: &str| -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        };
        let (mut valid, mut invalid, mut stripped, mut skipped) = (0, 0, 0, 0);
        let mut failures = Vec::new();
        for f in files {
            let p = format!(
                "{}/../vmmate-crypto/tests/wycheproof/{f}",
                env!("CARGO_MANIFEST_DIR")
            );
            let d: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
            for g in d["testGroups"].as_array().unwrap() {
                let pk = &g["publicKey"];
                let n = hexd(pk["modulus"].as_str().unwrap());
                let nz = n.iter().position(|&b| b != 0).unwrap();
                let n = &n[nz..];
                let e = hexd(pk["publicExponent"].as_str().unwrap());
                let sha = g["sha"].as_str().unwrap();
                let (name, a) = match sha {
                    "SHA-1" => ("SHA1", hash::Alg::Sha1),
                    "SHA-256" => ("SHA256", hash::Alg::Sha256),
                    "SHA-384" => ("SHA384", hash::Alg::Sha384),
                    "SHA-512" => ("SHA512", hash::Alg::Sha512),
                    _ => {
                        skipped += g["tests"].as_array().unwrap().len();
                        continue;
                    }
                };
                // BCRYPT_PSS_PADDING_INFO has one hash: MGF1 over another one is not expressible
                if pss && (g["mgf"].as_str() != Some("MGF1") || g["mgfSha"].as_str() != Some(sha)) {
                    skipped += g["tests"].as_array().unwrap().len();
                    continue;
                }
                let bits = vmmate_crypto::bn::bits(
                    &vmmate_crypto::bn::from_be(n, n.len().div_ceil(8)).unwrap(),
                );
                let blob = rsa_blob(n, &e, bits as u32);
                let (r, h) = import(Kind::Rsa, "RSAPUBLICBLOB", &blob);
                assert_eq!(r, Some(STATUS_SUCCESS), "{f}: key served");
                // SAFETY: the handle just made.
                let k = unsafe { pub_of(h) }.unwrap();
                let wname = wide_z(name);
                let salt = g["sLen"].as_u64().unwrap_or(0) as u32;
                #[repr(C)]
                struct Pss {
                    alg: *const u16,
                    salt: u32,
                }
                let p1: *const u16 = wname.as_ptr();
                let ps = Pss {
                    alg: wname.as_ptr(),
                    salt,
                };
                let (padp, flags) = if pss {
                    ((&raw const ps).cast_mut().cast::<c_void>(), PAD_PSS)
                } else {
                    ((&raw const p1).cast_mut().cast::<c_void>(), PAD_PKCS1)
                };
                for tc in g["tests"].as_array().unwrap() {
                    let id = tc["tcId"].as_u64().unwrap();
                    let msg = hexd(tc["msg"].as_str().unwrap());
                    let dg = hash::Hasher::digest(a, &msg);
                    let sig = hexd(tc["sig"].as_str().unwrap());
                    let run = |sig: &[u8]| {
                        let mut hh = dg[..a.output_len()].to_vec();
                        let mut sv = sig.to_vec();
                        let sp = if sv.is_empty() {
                            ptr::null_mut()
                        } else {
                            sv.as_mut_ptr()
                        };
                        // SAFETY: test buffers and padding structs.
                        unsafe {
                            verify(
                                k,
                                padp,
                                hh.as_mut_ptr(),
                                hh.len() as u32,
                                sp,
                                sv.len() as u32,
                                flags,
                            )
                        }
                    };
                    let want = match tc["result"].as_str().unwrap() {
                        "valid" => true,
                        "invalid" => false,
                        // MissingNull: encode-and-compare with NULL, as the crate run and Wine
                        _ => false,
                    };
                    let got = run(&sig) == STATUS_SUCCESS;
                    let known = SHORT_FORM_ACCEPTED.contains(&(*f, id));
                    if want {
                        valid += 1;
                    } else {
                        invalid += 1;
                    }
                    if got != (want || known) {
                        failures.push(format!("{f} #{id}: want {want}, got {got}"));
                    }
                    if known && !got {
                        failures.push(format!("{f} #{id}: listed short form now rejected"));
                    }
                    // the same integer without its leading zero bytes: the same answer (for
                    // <= k bytes; a longer form, e.g. "prepending 0's", is rejected as given)
                    let lz = sig.iter().take_while(|&&b| b == 0).count();
                    if lz > 0 && lz < sig.len() && sig.len() <= n.len() {
                        stripped += 1;
                        if (run(&sig[lz..]) == STATUS_SUCCESS) != got {
                            failures.push(format!(
                                "{f} #{id}: {lz} leading zeros left out: other answer"
                            ));
                        }
                    }
                }
                // SAFETY: ours, given up.
                unsafe { destroy(k) };
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        (valid, invalid, stripped, skipped)
    }

    /// Wycheproof "invalid" vectors this face accepts: none so far (a short signature is the same
    /// integer, so it is invalid in Wycheproof only if it is invalid as an integer too).
    const SHORT_FORM_ACCEPTED: &[(&str, u64)] = &[];

    #[test]
    fn wycheproof_rsa_pkcs1_through_bcrypt() {
        let t = wycheproof_rsa_bcrypt(
            &[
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
            ],
            false,
        );
        eprintln!("wycheproof bcrypt pkcs1 (valid, invalid, short forms, skipped): {t:?}");
    }

    #[test]
    fn wycheproof_rsa_pss_through_bcrypt() {
        let t = wycheproof_rsa_bcrypt(
            &[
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
            ],
            true,
        );
        eprintln!("wycheproof bcrypt pss (valid, invalid, short forms, skipped): {t:?}");
    }

    #[test]
    fn ecc_blob_rules() {
        // P-256 generator as the public point
        let gx = "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
        let gy = "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
        let hex = |s: &str| -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        };
        let mut b = Vec::new();
        b.extend(ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
        b.extend(32u32.to_le_bytes());
        b.extend(hex(gx));
        b.extend(hex(gy));
        let (r, h) = import(Kind::EcdsaP256, "ECCPUBLICBLOB", &b);
        assert_eq!(r, Some(STATUS_SUCCESS));
        // SAFETY: ours.
        let k = unsafe { pub_of(h) }.unwrap();
        assert_eq!(k.strength, 256);
        let PubKey::Ec(pk) = &k.key else { panic!() };
        assert!(pk.is_valid());
        // verify arguments: Wine's order of checks, then the signature
        let hash = [1u8; 32];
        let sig = [2u8; 64];
        // SAFETY: test buffers.
        unsafe {
            let hp = hash.as_ptr().cast_mut();
            let sp = sig.as_ptr().cast_mut();
            let pad = ptr::null_mut();
            assert_eq!(
                verify(k, pad, ptr::null_mut(), 32, sp, 64, 0),
                STATUS_INVALID_PARAMETER
            );
            assert_eq!(verify(k, pad, hp, 0, sp, 64, 0), STATUS_INVALID_PARAMETER);
            assert_eq!(verify(k, pad, hp, 32, sp, 0, 0), STATUS_INVALID_PARAMETER);
            assert_eq!(verify(k, pad, hp, 32, sp, 64, 0), STATUS_INVALID_SIGNATURE);
            assert_eq!(verify(k, pad, hp, 32, sp, 1, 0), STATUS_INVALID_SIGNATURE);
            destroy(k);
        }
        // trailing bytes accepted (Wine reads only header + 2 coordinates); short/mismatch -> Wine
        let mut long = b.clone();
        long.extend([0u8; 5]);
        let (r, h) = import(Kind::EcdsaP256, "PUBLICBLOB", &long);
        assert_eq!(r, Some(STATUS_SUCCESS));
        // SAFETY: ours.
        unsafe { destroy(pub_of(h).unwrap()) };
        assert_eq!(import(Kind::EcdsaP384, "ECCPUBLICBLOB", &b).0, None);
        assert_eq!(import(Kind::EcdsaP256, "ECCPUBLICBLOB", &b[..71]).0, None);
        assert_eq!(import(Kind::Rsa, "ECCPUBLICBLOB", &b).0, None);
        let mut c = b.clone();
        c[4] = 33;
        assert_eq!(import(Kind::EcdsaP256, "ECCPUBLICBLOB", &c).0, None);
        // an off-curve point imports (as in Wine) and never verifies
        let mut off = b.clone();
        off[71] ^= 1;
        let (r, h) = import(Kind::EcdsaP256, "ECCPUBLICBLOB", &off);
        assert_eq!(r, Some(STATUS_SUCCESS));
        // SAFETY: ours.
        let k = unsafe { pub_of(h) }.unwrap();
        let PubKey::Ec(pk) = &k.key else { panic!() };
        assert!(!pk.is_valid());
        // SAFETY: ours.
        unsafe { destroy(k) };
    }

    #[test]
    #[allow(
        unused_assignments,
        reason = "`pad` is read through the raw pointer `pp`"
    )]
    fn rsa_padding_rules() {
        let n = vec![0xc3u8; 256];
        let b = rsa_blob(&n, &[1, 0, 1], 2048);
        let (_, h) = import(Kind::Rsa, "RSAPUBLICBLOB", &b);
        // SAFETY: ours; test buffers.
        unsafe {
            let k = pub_of(h).unwrap();
            let hash = [7u8; 20];
            let sig = [1u8; 256];
            let hp = hash.as_ptr().cast_mut();
            let sp = sig.as_ptr().cast_mut();
            let sha1 = wide_z("SHA1");
            let aes = wide_z("AES");
            let mut pad: *const u16 = sha1.as_ptr();
            let pp = (&raw mut pad).cast::<c_void>();
            assert_eq!(
                verify(k, pp, hp, 20, sp, 256, PAD_PKCS1),
                STATUS_INVALID_SIGNATURE
            );
            assert_eq!(
                verify(k, ptr::null_mut(), hp, 20, sp, 256, PAD_PKCS1),
                STATUS_INVALID_PARAMETER
            );
            assert_eq!(verify(k, pp, hp, 20, sp, 256, 0), STATUS_INVALID_PARAMETER);
            pad = aes.as_ptr();
            assert_eq!(
                verify(k, pp, hp, 20, sp, 256, PAD_PKCS1),
                STATUS_NOT_SUPPORTED
            );
            pad = ptr::null();
            assert_eq!(
                verify(k, pp, hp, 20, sp, 256, PAD_PKCS1),
                STATUS_INVALID_SIGNATURE
            );
            // PSS with a NULL hash name
            let mut pss: [usize; 2] = [0, 32];
            let ps = pss.as_mut_ptr().cast::<c_void>();
            assert_eq!(
                verify(k, ps, hp, 20, sp, 256, PAD_PSS),
                STATUS_INVALID_SIGNATURE
            );
            assert_eq!(
                verify(k, ptr::null_mut(), hp, 20, sp, 256, PAD_PSS),
                STATUS_INVALID_PARAMETER
            );
            // MD2 goes to Wine: no Wine on the host -> NOT_IMPLEMENTED
            let md2 = wide_z("MD2");
            pad = md2.as_ptr();
            assert_eq!(
                verify(k, pp, hp, 16, sp, 256, PAD_PKCS1),
                STATUS_NOT_IMPLEMENTED
            );
            destroy(k);
        }
    }
}
