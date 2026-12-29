//! Feed signatures: ECDSA P-256 with SHA-256 (X9.62 DER signatures), verified by Apple's
//! Security framework against public keys compiled into the app (`keys.rs`). The publisher
//! signs with `openssl dgst -sha256 -sign` (scripts/package.sh `feed`), or any tool that
//! produces a DER ECDSA signature over the same bytes.
//!
//! The signed message is `DOMAIN || payload`: a signature over anything else (another
//! product's feed, a file signed with the same key for a different purpose) never verifies.

use crate::sys;
#[cfg(target_os = "macos")]
use crate::sys::Cf;

/// Domain separation prefix of every signed feed payload.
pub const DOMAIN: &[u8] = b"vmmate-update-feed-v1\n";

/// A licence key's purpose text, so an update signature never passes as a licence and the other
/// way round.
pub const LICENCE_DOMAIN: &[u8] = b"vmmate-licence-key-v1\n";

/// A trusted public key: an uncompressed P-256 point (X9.63: 0x04 || X || Y, 65 bytes).
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey(pub [u8; 65]);

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PublicKey({})", self.id())
    }
}

impl PublicKey {
    /// From 130 hex digits (X9.63) or the 182-hex-digit DER SubjectPublicKeyInfo openssl
    /// prints (`openssl ec -pubout -outform DER | xxd -p`), whose last 65 bytes are the point.
    pub fn from_hex(s: &str) -> Option<PublicKey> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let b = sys::unhex(&s)?;
        // id-ecPublicKey + prime256v1 SubjectPublicKeyInfo header (26 bytes).
        const SPKI: [u8; 26] = [
            0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
            0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
        ];
        let point: &[u8] = match b.len() {
            65 => &b,
            91 if b[..26] == SPKI => &b[26..],
            _ => return None,
        };
        if point[0] != 0x04 {
            return None;
        }
        let mut k = [0u8; 65];
        k.copy_from_slice(point);
        // Reject anything the Security framework does not accept as a P-256 public key.
        #[cfg(target_os = "macos")]
        sec_key(&k)?;
        Some(PublicKey(k))
    }

    /// The key's id in feeds: the first 8 bytes of SHA-256 of the point, hex.
    pub fn id(&self) -> String {
        sys::hex(&sys::sha256(&self.0)[..8])
    }

    pub fn hex(&self) -> String {
        sys::hex(&self.0)
    }

    /// Whether `sig` (DER) is this key's signature over `DOMAIN || payload`.
    pub fn verify(&self, payload: &[u8], sig: &[u8]) -> bool {
        self.verify_for(DOMAIN, payload, sig)
    }

    /// Whether `sig` (DER) is this key's signature over `domain || payload`.
    #[cfg(target_os = "macos")]
    pub fn verify_for(&self, domain: &[u8], payload: &[u8], sig: &[u8]) -> bool {
        if sig.is_empty() || sig.len() > 80 {
            return false;
        }
        let Some(key) = sec_key(&self.0) else {
            return false;
        };
        let mut msg = Vec::with_capacity(domain.len() + payload.len());
        msg.extend_from_slice(domain);
        msg.extend_from_slice(payload);
        let (Some(m), Some(s)) = (Cf::data(&msg), Cf::data(sig)) else {
            return false;
        };
        let mut err = std::ptr::null();
        // SAFETY: key, m and s are valid CF objects; the algorithm constant is a framework static.
        let ok = unsafe {
            sys::SecKeyVerifySignature(
                key.0,
                sys::kSecKeyAlgorithmECDSASignatureMessageX962SHA256,
                m.0,
                s.0,
                &mut err,
            )
        };
        if !err.is_null() {
            drop(Cf(err));
        }
        ok != 0
    }

    /// Without the Security framework nothing verifies, except this crate's own tests'
    /// `TestSigner` signatures (a test-only check that is never built outside `cargo test`).
    #[cfg(not(target_os = "macos"))]
    pub fn verify_for(&self, domain: &[u8], payload: &[u8], sig: &[u8]) -> bool {
        #[cfg(test)]
        {
            !sig.is_empty() && sig.len() <= 80 && sig == test_signature(self, domain, payload)
        }
        #[cfg(not(test))]
        {
            let _ = (domain, payload, sig);
            false
        }
    }
}

/// Convert a raw 64-byte P-256 signature (`r || s`, big-endian) to an X9.62 DER `ECDSA-Sig-Value`.
pub fn der_from_raw(raw: &[u8; 64]) -> Vec<u8> {
    fn push_int(out: &mut Vec<u8>, bytes: &[u8]) {
        let mut i = 0;
        while i + 1 < bytes.len() && bytes[i] == 0 {
            i += 1;
        }
        let trimmed = &bytes[i..];
        let pad = usize::from(trimmed[0] >= 0x80);
        out.push(0x02);
        out.push((trimmed.len() + pad) as u8);
        if pad == 1 {
            out.push(0x00);
        }
        out.extend_from_slice(trimmed);
    }

    let mut body = Vec::with_capacity(70);
    push_int(&mut body, &raw[..32]);
    push_int(&mut body, &raw[32..]);
    let mut der = Vec::with_capacity(2 + body.len());
    der.push(0x30);
    der.push(body.len() as u8);
    der.extend_from_slice(&body);
    der
}

#[cfg(target_os = "macos")]
fn sec_key(point: &[u8; 65]) -> Option<Cf> {
    let data = Cf::data(point)?;
    let bits = Cf::int(256)?;
    // SAFETY: the attribute keys and values are framework statics or objects we own.
    let attrs = unsafe {
        Cf::dict(&[
            (sys::kSecAttrKeyType, sys::kSecAttrKeyTypeECSECPrimeRandom),
            (sys::kSecAttrKeyClass, sys::kSecAttrKeyClassPublic),
            (sys::kSecAttrKeySizeInBits, bits.0),
        ])?
    };
    let mut err = std::ptr::null();
    // SAFETY: data and attrs are valid; err is a valid out-pointer.
    let k = unsafe { sys::SecKeyCreateWithData(data.0, attrs.0, &mut err) };
    if !err.is_null() {
        drop(Cf(err));
    }
    Cf::new(k)
}

/// A throwaway signing key that lives only in memory (never in a keychain): for tests and
/// the local end-to-end harness. Releases are signed with the release key outside vmmate.
#[cfg(target_os = "macos")]
pub struct TestSigner {
    key: Cf,
    pub public: PublicKey,
}

#[cfg(target_os = "macos")]
impl TestSigner {
    pub fn generate() -> Option<TestSigner> {
        let bits = Cf::int(256)?;
        // SAFETY: framework statics and our own number.
        let attrs = unsafe {
            Cf::dict(&[
                (sys::kSecAttrKeyType, sys::kSecAttrKeyTypeECSECPrimeRandom),
                (sys::kSecAttrKeySizeInBits, bits.0),
            ])?
        };
        let mut err = std::ptr::null();
        // SAFETY: attrs is valid; no kSecAttrIsPermanent: the key is not stored anywhere.
        let key = Cf::new(unsafe { sys::SecKeyCreateRandomKey(attrs.0, &mut err) });
        if !err.is_null() {
            drop(Cf(err));
        }
        let key = key?;
        // SAFETY: key is a valid private SecKey.
        let public = Cf::new(unsafe { sys::SecKeyCopyPublicKey(key.0) })?;
        let mut err = std::ptr::null();
        // SAFETY: public is a valid SecKey.
        let ext = Cf::new(unsafe { sys::SecKeyCopyExternalRepresentation(public.0, &mut err) });
        if !err.is_null() {
            drop(Cf(err));
        }
        let b = ext?.bytes();
        let point: [u8; 65] = b.try_into().ok()?;
        Some(TestSigner {
            key,
            public: PublicKey(point),
        })
    }

    /// DER signature over `DOMAIN || payload`.
    pub fn sign(&self, payload: &[u8]) -> Vec<u8> {
        self.sign_for(DOMAIN, payload)
    }

    /// DER signature over `domain || payload`.
    pub fn sign_for(&self, domain: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut msg = Vec::with_capacity(domain.len() + payload.len());
        msg.extend_from_slice(domain);
        msg.extend_from_slice(payload);
        let Some(m) = Cf::data(&msg) else {
            return Vec::new();
        };
        let mut err = std::ptr::null();
        // SAFETY: key and m are valid CF objects.
        let sig = Cf::new(unsafe {
            sys::SecKeyCreateSignature(
                self.key.0,
                sys::kSecKeyAlgorithmECDSASignatureMessageX962SHA256,
                m.0,
                &mut err,
            )
        });
        if !err.is_null() {
            drop(Cf(err));
        }
        sig.map(|s| s.bytes()).unwrap_or_default()
    }
}

/// The test signature of the non-macOS build: SHA-256 over the key and `domain || payload`.
/// Anyone with the public key can make one, so it exists only under `cfg(test)`: it lets the
/// store, floor and parsing tests run on Linux, where they only need a payload or key change
/// to break the signature.
#[cfg(all(test, not(target_os = "macos")))]
pub(crate) fn test_signature(key: &PublicKey, domain: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut h = sys::Sha256::new();
    h.update(&key.0);
    h.update(domain);
    h.update(payload);
    h.finish().to_vec()
}

/// [`TestSigner`] of the non-macOS test build: a random key whose signatures only the
/// test-only verifier above accepts.
#[cfg(all(test, not(target_os = "macos")))]
pub struct TestSigner {
    pub public: PublicKey,
}

#[cfg(all(test, not(target_os = "macos")))]
impl TestSigner {
    pub fn generate() -> Option<TestSigner> {
        use std::io::Read as _;
        let mut seed = [0u8; 32];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut seed))
            .ok()?;
        let mut k = [0u8; 65];
        k[0] = 0x04;
        let x = sys::sha256(&seed);
        k[1..33].copy_from_slice(&x);
        k[33..].copy_from_slice(&sys::sha256(&x));
        Some(TestSigner {
            public: PublicKey(k),
        })
    }

    pub fn sign(&self, payload: &[u8]) -> Vec<u8> {
        self.sign_for(DOMAIN, payload)
    }

    pub fn sign_for(&self, domain: &[u8], payload: &[u8]) -> Vec<u8> {
        test_signature(&self.public, domain, payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_verify_and_tamper() {
        let s = TestSigner::generate().unwrap();
        let sig = s.sign(b"hello");
        assert!(s.public.verify(b"hello", &sig));
        assert!(!s.public.verify(b"hellO", &sig), "payload changed");
        let mut bad = sig.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(!s.public.verify(b"hello", &bad), "signature changed");
        let other = TestSigner::generate().unwrap();
        assert!(!other.public.verify(b"hello", &sig), "another key");
        assert!(!s.public.verify(b"hello", &[]));
        // Same bytes without the domain prefix were never signed.
        assert!(!s.public.verify(&[DOMAIN, b"hello"].concat(), &sig));
    }

    #[test]
    fn key_parsing() {
        let s = TestSigner::generate().unwrap();
        let k = PublicKey::from_hex(&s.public.hex()).unwrap();
        assert_eq!(k, s.public);
        assert_eq!(k.id().len(), 16);
        // the SPKI form openssl prints
        let spki = format!(
            "3059301306072a8648ce3d020106082a8648ce3d030107034200{}",
            s.public.hex()
        );
        assert_eq!(PublicKey::from_hex(&spki).unwrap(), s.public);
        // not a point on the curve (only the Security framework checks the curve)
        #[cfg(target_os = "macos")]
        {
            let mut junk = s.public.0;
            junk[10] ^= 0xff;
            assert!(PublicKey::from_hex(&sys::hex(&junk)).is_none());
        }
        assert!(PublicKey::from_hex("04").is_none());
    }

    #[test]
    fn domains_are_separated() {
        let s = TestSigner::generate().unwrap();
        let feed_sig = s.sign_for(DOMAIN, b"payload");
        assert!(s.public.verify_for(DOMAIN, b"payload", &feed_sig));
        assert!(!s.public.verify_for(LICENCE_DOMAIN, b"payload", &feed_sig));

        let licence_sig = s.sign_for(LICENCE_DOMAIN, b"payload");
        assert!(
            s.public
                .verify_for(LICENCE_DOMAIN, b"payload", &licence_sig)
        );
        assert!(!s.public.verify_for(DOMAIN, b"payload", &licence_sig));
    }

    #[test]
    fn der_from_raw_encodings() {
        assert_eq!(
            der_from_raw(&[0u8; 64]),
            vec![0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x00]
        );

        let mut high = [0u8; 64];
        high[..32].fill(0x80);
        high[32..].fill(0xff);
        let mut want_high = vec![0x30, 0x46, 0x02, 0x21, 0x00];
        want_high.extend_from_slice(&[0x80; 32]);
        want_high.extend_from_slice(&[0x02, 0x21, 0x00]);
        want_high.extend_from_slice(&[0xff; 32]);
        assert_eq!(der_from_raw(&high), want_high);

        let mut leading = [0u8; 64];
        leading[30] = 0x01;
        leading[31] = 0x02;
        leading[62] = 0x80;
        leading[63] = 0x03;
        assert_eq!(
            der_from_raw(&leading),
            vec![
                0x30, 0x09, 0x02, 0x02, 0x01, 0x02, 0x02, 0x03, 0x00, 0x80, 0x03
            ]
        );
    }
}
