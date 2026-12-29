// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bcrypt/LICENSE)
//! Our bcrypt objects (algorithm providers, hashes, keys) and how a handle is told apart from
//! Wine's.
//!
//! Each object is a `Box` whose first word is a magic number of ours (`VMA0`, `VMH0`, `VMK0`),
//! never one of Wine's (`ALG0`, `HASH`, `KEY0`, `SCRT`). A handle is classified the way Wine's
//! `get_object` does: null, a pseudo-handle (low bit set: index = handle >> 4), or a pointer whose
//! first ULONG is read. Destroying an object clears its magic before the memory is freed, so a
//! stale handle no longer classifies as ours.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use vmmate_crypto::hash::{self, Hasher};
use vmmate_crypto::hmac::Hmac;

pub const MAGIC_ALG: u32 = u32::from_le_bytes(*b"VMA0");
pub const MAGIC_HASH: u32 = u32::from_le_bytes(*b"VMH0");
pub const MAGIC_KEY: u32 = u32::from_le_bytes(*b"VMK0");
pub const MAGIC_PUB: u32 = u32::from_le_bytes(*b"VMP0");

/// Wine's key magic (`('K' << 24) | ('E' << 16) | ('Y' << 8) | '0'`): only compared, never written.
pub const WINE_MAGIC_KEY: u32 =
    (b'K' as u32) << 24 | (b'E' as u32) << 16 | (b'Y' as u32) << 8 | b'0' as u32;

/// What an algorithm provider of ours computes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Hash(hash::Alg),
    Aes,
    /// RSA and RSA_SIGN: public-key verify ours, everything else Wine's (shadow handles)
    Rsa,
    RsaSign,
    /// ECDSA on one curve: public-key verify ours, everything else Wine's
    EcdsaP256,
    EcdsaP384,
}

impl Kind {
    /// The name `BCryptOpenAlgorithmProvider` takes (and the AlgorithmName property).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Hash(hash::Alg::Md5) => "MD5",
            Self::Hash(hash::Alg::Sha1) => "SHA1",
            Self::Hash(hash::Alg::Sha256) => "SHA256",
            Self::Hash(hash::Alg::Sha384) => "SHA384",
            Self::Hash(hash::Alg::Sha512) => "SHA512",
            Self::Aes => "AES",
            Self::Rsa => "RSA",
            Self::RsaSign => "RSA_SIGN",
            Self::EcdsaP256 => "ECDSA_P256",
            Self::EcdsaP384 => "ECDSA_P384",
        }
    }

    /// An asymmetric algorithm (only public-key verification is ours).
    #[must_use]
    pub fn is_asym(self) -> bool {
        matches!(
            self,
            Self::Rsa | Self::RsaSign | Self::EcdsaP256 | Self::EcdsaP384
        )
    }

    /// Wine's pseudo-handle for the same algorithm (the shadow of a public key of ours).
    #[must_use]
    pub fn pseudo_handle(self) -> Option<usize> {
        Some(match self {
            Self::Rsa => 0xe1,
            Self::EcdsaP256 => 0x2e1,
            Self::EcdsaP384 => 0x2f1,
            Self::RsaSign => 0x311,
            _ => return None,
        })
    }

    /// Wine's object length table (what apps size their object buffers by).
    #[must_use]
    pub fn object_length(self) -> u32 {
        match self {
            Self::Hash(hash::Alg::Md5) => 274,
            Self::Hash(hash::Alg::Sha1) => 278,
            Self::Hash(hash::Alg::Sha256) => 286,
            Self::Hash(hash::Alg::Sha384 | hash::Alg::Sha512) => 382,
            Self::Aes => 654,
            Self::Rsa | Self::RsaSign | Self::EcdsaP256 | Self::EcdsaP384 => 0,
        }
    }

    #[must_use]
    pub fn from_name(n: &[u16]) -> Option<Self> {
        let all = [
            Self::Hash(hash::Alg::Md5),
            Self::Hash(hash::Alg::Sha1),
            Self::Hash(hash::Alg::Sha256),
            Self::Hash(hash::Alg::Sha384),
            Self::Hash(hash::Alg::Sha512),
            Self::Aes,
            Self::Rsa,
            Self::RsaSign,
            Self::EcdsaP256,
            Self::EcdsaP384,
        ];
        all.into_iter().find(|k| {
            let s = k.name().as_bytes();
            s.len() == n.len() && s.iter().zip(n).all(|(a, b)| u16::from(*a) == *b)
        })
    }
}

/// Wine's `enum chain_mode` (the numbers are only ours, but keep its order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Mode {
    Cbc = 0,
    Ecb = 1,
    Cfb = 2,
    Ccm = 3,
    Gcm = 4,
}

impl Mode {
    #[must_use]
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Ecb,
            2 => Self::Cfb,
            3 => Self::Ccm,
            4 => Self::Gcm,
            _ => Self::Cbc,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Cbc => "ChainingModeCBC",
            Self::Ecb => "ChainingModeECB",
            Self::Cfb => "ChainingModeCFB",
            Self::Ccm => "ChainingModeCCM",
            Self::Gcm => "ChainingModeGCM",
        }
    }

    /// The modes Wine's AES accepts (CCM is not among them).
    #[must_use]
    pub fn from_name(n: &[u16]) -> Option<Self> {
        [Self::Ecb, Self::Cbc, Self::Gcm, Self::Cfb]
            .into_iter()
            .find(|m| eq_wide(m.name(), n))
    }
}

/// ASCII `s` equals the UTF-16 `w` (no terminator).
#[must_use]
pub fn eq_wide(s: &str, w: &[u16]) -> bool {
    s.len() == w.len() && s.bytes().zip(w).all(|(a, b)| u16::from(a) == *b)
}

pub const HMAC_FLAG: u32 = 0x8;
pub const REUSABLE_FLAG: u32 = 0x20;

/// An algorithm provider of ours.
#[repr(C)]
pub struct Alg {
    magic: AtomicU32,
    pub kind: Kind,
    /// [`Mode`] as u32 (AES; set by BCryptSetProperty)
    pub mode: AtomicU32,
    pub flags: u32,
    /// Wine's own handle for this algorithm, opened on first need (calls only Wine implements)
    pub shadow: AtomicUsize,
}

impl Alg {
    #[must_use]
    pub fn new(kind: Kind, flags: u32) -> Box<Self> {
        Box::new(Self {
            magic: AtomicU32::new(MAGIC_ALG),
            kind,
            mode: AtomicU32::new(Mode::Cbc as u32),
            flags,
            shadow: AtomicUsize::new(0),
        })
    }

    #[must_use]
    pub fn mode(&self) -> Mode {
        Mode::from_u32(self.mode.load(Ordering::Relaxed))
    }
}

/// A hash object: plain or HMAC, with Wine's reusable flag.
#[repr(C)]
pub struct HashObj {
    magic: AtomicU32,
    pub alg: hash::Alg,
    pub reusable: bool,
    /// A non-reusable hash that BCryptDeriveKeyCapi finished: Windows answers STATUS_INVALID_HANDLE for every
    /// later HashData, FinishHash and DeriveKeyCapi on it (Wine's tests/bcrypt.c test_DeriveKeyCapi, todo_wine
    /// on Wine). After BCryptFinishHash no test or document settles what Windows does: the state restarts.
    pub spent: bool,
    pub state: HashState,
}

#[derive(Clone)]
#[allow(
    clippy::large_enum_variant,
    reason = "inside the boxed hash object; one per handle"
)]
pub enum HashState {
    Plain(Hasher),
    Mac(Hmac),
}

impl HashState {
    pub fn update(&mut self, d: &[u8]) {
        match self {
            Self::Plain(h) => h.update(d),
            Self::Mac(m) => m.update(d),
        }
    }

    /// The digest; the state is reset for the next message (keyed for HMAC).
    pub fn finish_into(&mut self, out: &mut [u8]) {
        match self {
            Self::Plain(h) => h.finish_into(out),
            Self::Mac(m) => m.finish_into(out),
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Plain(h) => h.reset(),
            Self::Mac(m) => m.reset(),
        }
    }
}

impl HashObj {
    #[must_use]
    pub fn new(alg: hash::Alg, state: HashState, reusable: bool) -> Box<Self> {
        Box::new(Self {
            magic: AtomicU32::new(MAGIC_HASH),
            alg,
            reusable,
            spent: false,
            state,
        })
    }
}

/// A symmetric (AES) key: its secret, expanded key, mode and chaining state, behind the key's lock
/// (Wine's per-key critical section).
///
/// No app memory is read or written while `inner` is held unless the caller probed it first
/// ([`crate::imp`]'s `probe`): a fault there raises an SEH exception that unwinds through our
/// frames, and with panic=abort no Rust drop runs on that unwind, so a held lock would stay held.
/// The chaining mode and key length are mirrored outside the lock for the property queries.
#[repr(C)]
pub struct KeyObj {
    magic: AtomicU32,
    /// `inner.mode` as a number (Mode::from_u32), kept equal under the lock
    mode: AtomicU32,
    /// the secret's length in bytes (fixed for the key's life)
    pub secret_len: usize,
    pub inner: Mutex<KeyState>,
}

pub struct KeyState {
    pub mode: Mode,
    pub secret: Vec<u8>,
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    /// expanded in place on the heap (no stack copy of the round keys)
    pub aes: Box<vmmate_crypto::aes::Aes>,
    /// the IV the caller last gave (Wine's `key->u.s.vector`); None until one is given
    pub vector: Option<Vec<u8>>,
    /// the running chaining value per direction, [encrypt, decrypt] (CBC: last ciphertext block,
    /// CFB8: shift register): Wine's gnutls handle keeps one per direction (a CIPHER_BLOCK cipher
    /// has ctx_enc and ctx_dec), and a vector reset restarts both (BC3 r7, seed 3 case 34136)
    pub chain: [[u8; 16]; 2],
}

impl Drop for KeyState {
    fn drop(&mut self) {
        vmmate_crypto::zeroize(&mut self.secret);
        if let Some(v) = &mut self.vector {
            vmmate_crypto::zeroize(v);
        }
        vmmate_crypto::zeroize(self.chain.as_flattened_mut());
    }
}

impl KeyState {
    /// None when `secret` is not an AES key length (the caller checked Wine's rules first).
    #[must_use]
    pub fn new(mode: Mode, secret: &[u8]) -> Option<Self> {
        // the key schedule runs on the secret: data-independent timing for it too
        let _dit = vmmate_crypto::Dit::on();
        Some(Self {
            mode,
            #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
            aes: vmmate_crypto::aes::Aes::new(secret)?,
            secret: secret.to_vec(),
            vector: None,
            chain: [[0; 16]; 2],
        })
    }

    /// Wine's `key_symmetric_set_vector`: keep the caller's IV, and restart the chaining value
    /// from it (or from zeros) when forced or when the IV changed.
    pub fn set_vector(&mut self, iv: Option<&[u8]>, force: bool) {
        let same = match (&self.vector, iv) {
            (None, None) => true,
            (Some(a), Some(b)) => a.as_slice() == b,
            _ => false,
        };
        if let Some(b) = iv {
            if let Some(old) = &mut self.vector {
                vmmate_crypto::zeroize(old);
            }
            self.vector = Some(b.to_vec());
        }
        if force || !same {
            let mut c = [0; 16];
            if let Some(v) = &self.vector {
                let n = v.len().min(16);
                c[..n].copy_from_slice(&v[..n]);
            }
            self.chain = [c; 2];
        }
    }
}

impl KeyObj {
    #[must_use]
    pub fn new(state: KeyState) -> Box<Self> {
        Box::new(Self {
            magic: AtomicU32::new(MAGIC_KEY),
            mode: AtomicU32::new(state.mode as u32),
            secret_len: state.secret.len(),
            inner: Mutex::new(state),
        })
    }

    /// The chaining mode, without the lock.
    #[must_use]
    pub fn mode(&self) -> Mode {
        Mode::from_u32(self.mode.load(Ordering::Relaxed))
    }

    /// Sets the chaining mode (the caller holds `inner`'s lock and passes its state).
    pub fn set_mode(&self, st: &mut KeyState, m: Mode) {
        st.mode = m;
        self.mode.store(m as u32, Ordering::Relaxed);
    }
}

/// The verification key of a public key object.
pub enum PubKey {
    Rsa(vmmate_crypto::rsa::PublicKey),
    Ec(vmmate_crypto::ecdsa::PublicKey),
}

/// A public key of ours (RSAPUBLICBLOB / ECCPUBLICBLOB imports): immutable after creation, so
/// verifications on one key run concurrently without a lock. Calls we do not serve go to a Wine key
/// imported from the same blob on first need (`shadow`).
#[repr(C)]
pub struct PubKeyObj {
    magic: AtomicU32,
    pub kind: Kind,
    pub key: PubKey,
    /// what KeyStrength answers (Wine: the RSA blob's BitLength, the curve size for ECDSA)
    pub strength: u32,
    /// the imported blob (public data) and its type, for the shadow import
    pub blob: Box<[u8]>,
    pub blob_type: &'static str,
    /// Wine's key standing in for this one (0 until needed)
    pub shadow: AtomicUsize,
}

impl PubKeyObj {
    #[must_use]
    pub fn new(
        kind: Kind,
        key: PubKey,
        strength: u32,
        blob: Box<[u8]>,
        blob_type: &'static str,
    ) -> Box<Self> {
        Box::new(Self {
            magic: AtomicU32::new(MAGIC_PUB),
            kind,
            key,
            strength,
            blob,
            blob_type,
            shadow: AtomicUsize::new(0),
        })
    }

    /// A copy without the shadow (BCryptDuplicateKey).
    #[must_use]
    pub fn duplicate(&self) -> Box<Self> {
        let key = match &self.key {
            PubKey::Rsa(k) => PubKey::Rsa(k.clone()),
            PubKey::Ec(k) => PubKey::Ec(*k),
        };
        Self::new(
            self.kind,
            key,
            self.strength,
            self.blob.clone(),
            self.blob_type,
        )
    }
}

/// What a handle is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    Null,
    /// a pseudo-handle of an algorithm we serve: (kind, mode, flags)
    Pseudo(Kind, Mode, u32),
    /// a pseudo-handle we do not serve (Wine's)
    OtherPseudo,
    Alg(*const Alg),
    Hash(*mut HashObj),
    Key(*const KeyObj),
    PubKey(*const PubKeyObj),
    /// anything else: Wine's object (or garbage, which Wine answers for)
    Foreign,
}

/// Pseudo-handle index -> what we serve (Windows' BCRYPT_*_ALG_HANDLE order, as Wine's table).
fn pseudo(idx: usize) -> Option<(Kind, Mode, u32)> {
    pseudo_entry(idx).filter(|p| crate::imp::in_scope(p.0))
}

/// The pseudo-handle table before the serve narrowing ([`crate::imp::in_scope`]).
pub(crate) fn pseudo_entry(idx: usize) -> Option<(Kind, Mode, u32)> {
    use hash::Alg as H;
    // the i386 face serves nothing (see imp::AES_AVAILABLE, imp::SERVES); the RNG is Wine's
    if !crate::imp::SERVES {
        return None;
    }
    let aes = crate::imp::AES_AVAILABLE;
    Some(match idx {
        2 => (Kind::Hash(H::Md5), Mode::Cbc, 0),
        3 => (Kind::Hash(H::Sha1), Mode::Cbc, 0),
        4 => (Kind::Hash(H::Sha256), Mode::Cbc, 0),
        5 => (Kind::Hash(H::Sha384), Mode::Cbc, 0),
        6 => (Kind::Hash(H::Sha512), Mode::Cbc, 0),
        9 => (Kind::Hash(H::Md5), Mode::Cbc, HMAC_FLAG),
        10 => (Kind::Hash(H::Sha1), Mode::Cbc, HMAC_FLAG),
        11 => (Kind::Hash(H::Sha256), Mode::Cbc, HMAC_FLAG),
        12 => (Kind::Hash(H::Sha384), Mode::Cbc, HMAC_FLAG),
        13 => (Kind::Hash(H::Sha512), Mode::Cbc, HMAC_FLAG),
        14 => (Kind::Rsa, Mode::Cbc, 0),
        46 => (Kind::EcdsaP256, Mode::Cbc, 0),
        47 => (Kind::EcdsaP384, Mode::Cbc, 0),
        49 => (Kind::RsaSign, Mode::Cbc, 0),
        26 if aes => (Kind::Aes, Mode::Cbc, 0),
        27 if aes => (Kind::Aes, Mode::Ecb, 0),
        28 if aes => (Kind::Aes, Mode::Cfb, 0),
        30 if aes => (Kind::Aes, Mode::Gcm, 0),
        _ => return None,
    })
}

/// Classifies a handle.
///
/// # Safety
/// A non-null, non-pseudo, 4-byte-aligned handle is read as a ULONG, as Wine does: the caller
/// passes a handle it got from bcrypt (or answers for the garbage it passes, as on Windows).
#[must_use]
pub unsafe fn classify(h: usize) -> Handle {
    if h == 0 {
        return Handle::Null;
    }
    if h & 1 == 1 {
        return pseudo(h >> 4).map_or(Handle::OtherPseudo, |(k, m, f)| Handle::Pseudo(k, m, f));
    }
    if !h.is_multiple_of(align_of::<u32>()) {
        return Handle::Foreign;
    }
    // SAFETY: the caller's handle, read as Wine's get_object reads it.
    let magic = unsafe { core::ptr::read_volatile(h as *const u32) };
    match magic {
        MAGIC_ALG if h.is_multiple_of(align_of::<Alg>()) => Handle::Alg(h as *const Alg),
        MAGIC_HASH if h.is_multiple_of(align_of::<HashObj>()) => Handle::Hash(h as *mut HashObj),
        MAGIC_KEY if h.is_multiple_of(align_of::<KeyObj>()) => Handle::Key(h as *const KeyObj),
        MAGIC_PUB if h.is_multiple_of(align_of::<PubKeyObj>()) => {
            Handle::PubKey(h as *const PubKeyObj)
        }
        _ => Handle::Foreign,
    }
}

/// Whether `h` is one of Wine's key objects (its magic), for the checks Wine makes on a second key.
///
/// # Safety
/// As [`classify`].
#[must_use]
pub unsafe fn is_wine_key(h: usize) -> bool {
    // SAFETY: as classify.
    h != 0
        && h & 1 == 0
        && h.is_multiple_of(4)
        && unsafe { core::ptr::read_volatile(h as *const u32) } == WINE_MAGIC_KEY
}

/// Clears an object's magic and frees it.
///
/// # Safety
/// `p` came from `Box::into_raw` of that type and is not used again.
pub unsafe fn destroy<T: Magic>(p: *mut T) {
    // SAFETY: the caller's object.
    unsafe {
        (*p).clear_magic();
        drop(Box::from_raw(p));
    }
}

pub trait Magic {
    fn clear_magic(&self);
}

macro_rules! magic_impl {
    ($($t:ty),*) => {$(
        impl Magic for $t {
            fn clear_magic(&self) {
                self.magic.store(0, Ordering::SeqCst);
            }
        }
    )*};
}
magic_impl!(Alg, HashObj, KeyObj, PubKeyObj);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    fn classify_ours_wine_pseudo() {
        let a = Box::into_raw(Alg::new(Kind::Aes, 0));
        // SAFETY: our own object, and a fake Wine object below.
        unsafe {
            assert_eq!(classify(a as usize), Handle::Alg(a));
            let wine: Box<[u32; 4]> = Box::new([u32::from_le_bytes(*b"0GLA"), 0, 0, 0]);
            assert_eq!(classify(&*wine as *const _ as usize), Handle::Foreign);
            assert_eq!(classify(0), Handle::Null);
            assert_eq!(
                classify(0x41),
                Handle::Pseudo(Kind::Hash(hash::Alg::Sha256), Mode::Cbc, 0)
            );
            assert_eq!(
                classify(0xb1),
                Handle::Pseudo(Kind::Hash(hash::Alg::Sha256), Mode::Cbc, HMAC_FLAG)
            );
            assert_eq!(classify(0x71), Handle::OtherPseudo); // RC4
            assert_eq!(classify(0x1d1), Handle::OtherPseudo); // AES-CCM
            assert_eq!(classify(0x1e1), Handle::Pseudo(Kind::Aes, Mode::Gcm, 0));
            assert_eq!(classify(0xe1), Handle::Pseudo(Kind::Rsa, Mode::Cbc, 0));
            assert_eq!(
                classify(0x2e1),
                Handle::Pseudo(Kind::EcdsaP256, Mode::Cbc, 0)
            );
            assert_eq!(
                classify(0x2f1),
                Handle::Pseudo(Kind::EcdsaP384, Mode::Cbc, 0)
            );
            assert_eq!(classify(0x311), Handle::Pseudo(Kind::RsaSign, Mode::Cbc, 0));
            assert_eq!(classify(0xf1), Handle::OtherPseudo); // ECDSA (curve by property)
            assert_eq!(classify(0x2a1), Handle::OtherPseudo); // ECDH_P256
            destroy(a);
        }
    }

    #[test]
    fn names() {
        let w: Vec<u16> = "SHA384".encode_utf16().collect();
        assert_eq!(Kind::from_name(&w), Some(Kind::Hash(hash::Alg::Sha384)));
        let w: Vec<u16> = "sha384".encode_utf16().collect();
        assert_eq!(Kind::from_name(&w), None);
        let w: Vec<u16> = "ChainingModeGCM".encode_utf16().collect();
        assert_eq!(Mode::from_name(&w), Some(Mode::Gcm));
        let w: Vec<u16> = "ChainingModeCCM".encode_utf16().collect();
        assert_eq!(Mode::from_name(&w), None);
    }

    #[test]
    fn set_vector_rules() {
        let mut k = KeyState::new(Mode::Cbc, &[1; 16]).unwrap();
        k.chain = [[9; 16]; 2];
        k.set_vector(None, false);
        assert_eq!(
            k.chain, [[9; 16]; 2],
            "no IV before and none now: the chain continues"
        );
        k.set_vector(Some(&[5; 16]), false);
        assert_eq!(k.chain, [[5; 16]; 2]);
        k.chain = [[7; 16]; 2];
        k.set_vector(Some(&[5; 16]), false);
        assert_eq!(
            k.chain, [[7; 16]; 2],
            "the same IV again: the chain continues"
        );
        k.set_vector(Some(&[5; 16]), true);
        assert_eq!(k.chain, [[5; 16]; 2], "forced (padding)");
        k.chain = [[7; 16]; 2];
        k.set_vector(None, false);
        assert_eq!(
            k.chain, [[5; 16]; 2],
            "no IV while one is kept: restart from the kept one"
        );
    }
}

#[cfg(test)]
mod serve_tests {
    /// The x86 faces serve only with the test-build feature serve-x86, and never AES (vmmate-crypto's
    /// AES is ARMv8-only): pseudo-handles and BCryptOpenAlgorithmProvider agree.
    #[test]
    fn x86_serves_only_with_the_feature_and_never_aes() {
        assert_eq!(
            super::pseudo(4).is_some(),
            crate::imp::SERVES,
            "SHA256 pseudo-handle"
        );
        assert_eq!(
            super::pseudo(26).is_some(),
            crate::imp::AES_AVAILABLE,
            "AES pseudo-handle"
        );
        let aes: Vec<u16> = "AES\0".encode_utf16().collect();
        let mut h = 0usize;
        // SAFETY: a NUL-terminated name and a local out-handle
        let r = unsafe {
            crate::imp::open_algorithm_provider(&mut h, aes.as_ptr(), std::ptr::null(), 0)
        };
        if !crate::imp::AES_AVAILABLE {
            assert_eq!(r, None, "AES declines to Wine where the face has no AES");
        }
    }
}
