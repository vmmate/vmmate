//! What the shipped app trusts and where it looks. Release-operator items (docs/release/v1-checklist.md
//! G3): the feed signing key pair (its private half never enters this repository; only the
//! public half below) and the download host (DEFAULT_FEED_URL: updates.vmmate.com).

use crate::crypto::PublicKey;

pub const PRODUCT: &str = "vmmate";
pub const CHANNEL: &str = "release";
pub const BUNDLE_ID: &str = "com.oleg.vmmate";
/// Developer ID team: Oleg Kozynenko (FK4W6G9MQH).
pub const TEAM_ID: &str = "FK4W6G9MQH";

/// The update host's feed address, the one place it is written (domain
/// vmmate.com; Cloudflare R2 behind the custom domain `updates.vmmate.com`). The signed compat DB
/// is published beside it (`compatdb.json` in the same folder). Setting up the domain and the bucket is
/// a release-operator task (docs/release/update-hosting.md); until `updates.vmmate.com` resolves, an update
/// check just fails to connect ("couldn't check"), nothing else changes.
pub const DEFAULT_FEED_URL: &str = "https://updates.vmmate.com/appcast.json";

/// The feed's address: `DEFAULT_FEED_URL`, or another one given at build time
/// (`VMMATE_UPDATE_FEED_URL`, e.g. a staging bucket). A placeholder under `.invalid` (RFC 2606:
/// never resolves) keeps updates off: the app then makes no update requests (`Config::configured`).
pub const FEED_URL: &str = match option_env!("VMMATE_UPDATE_FEED_URL") {
    Some(u) => u,
    None => DEFAULT_FEED_URL,
};

/// The lowest feed sequence this build accepts, set at build time (`VMMATE_UPDATE_SEQUENCE_FLOOR`,
/// decimal; `scripts/package.sh` passes the build's Unix time, the unit `package.sh feed` uses for
/// sequences): a feed signed before this build was made is a replay even on a Mac whose
/// remembered state was lost (fix-ctl U1). 0 when unset.
pub const SEQUENCE_FLOOR: u64 = match option_env!("VMMATE_UPDATE_SEQUENCE_FLOOR") {
    Some(s) => parse_decimal(s),
    None => 0,
};

/// A decimal number at compile time; anything else stops the build.
const fn parse_decimal(s: &str) -> u64 {
    let b = s.as_bytes();
    assert!(!b.is_empty(), "VMMATE_UPDATE_SEQUENCE_FLOOR is empty");
    let mut i = 0;
    let mut n: u64 = 0;
    while i < b.len() {
        assert!(
            b[i].is_ascii_digit(),
            "VMMATE_UPDATE_SEQUENCE_FLOOR is not a decimal number"
        );
        n = n * 10 + (b[i] - b'0') as u64;
        i += 1;
    }
    n
}

/// Trusted feed signing keys: uncompressed P-256 points (130 hex digits), or openssl's DER
/// SubjectPublicKeyInfo in hex (as here). Generated on the build Mac on 2026-11-11 with
/// `scripts/release/key-ceremony.sh` (docs/release/update-hosting.md, "Key ceremony"); only the
/// public halves are in this repository. Key id: the first 16 hex digits of SHA-256 of the 65-byte point
/// (`PublicKey::id`). `scripts/package.sh feed` and `scripts/feed-upload-r2.sh` read the quoted hex of
/// this block: keep each key a literal here. No test or stand-in key is ever listed: tests pass their
/// own keys to the verifier, and `tests/release_keys.rs` pins this list in a non-test build.
pub const RELEASE_KEYS: &[&str] = &[
    // everyday key, 2026-11-11 (id c6ebe6c6a1400ee3): signs every feed; private half in the
    // release login Keychain (scripts/feed-sign.sh)
    "3059301306072a8648ce3d020106082a8648ce3d030107034200044644b1eb4939e1a0c1a6a8d196c3795ca00e8da6da887471af1b8150e4c5a88e8a036e7b5aec553d7f28ca5c460c78b2825795a034b1cc0c485bd568acc3fb31",
    // recovery key, 2026-11-11 (id eca8b221227c3848): revokes a lost or stolen everyday key; private
    // half only in an encrypted disk image kept off the Mac
    "3059301306072a8648ce3d020106082a8648ce3d030107034200041cf2e87758fdf8067ef3d637d2708dc832f7f529c5ea458bcca5cc3f469627a40cde331dc2ef30522a50440a8294f6b47dcf33c1b85c0ba32847652dec547154",
];

/// The keys allowed to sign a feed with `revoked_keys` (feed.rs): the recovery key only, so a
/// stolen everyday key cannot revoke the key that replaces it. Each entry is also in `RELEASE_KEYS`.
pub const REVOKER_KEYS: &[&str] = &[
    // recovery key, 2026-11-11 (id eca8b221227c3848)
    "3059301306072a8648ce3d020106082a8648ce3d030107034200041cf2e87758fdf8067ef3d637d2708dc832f7f529c5ea458bcca5cc3f469627a40cde331dc2ef30522a50440a8294f6b47dcf33c1b85c0ba32847652dec547154",
];

/// Key ids of `REVOKER_KEYS`.
pub fn revoker_ids() -> Vec<String> {
    REVOKER_KEYS
        .iter()
        .filter_map(|h| PublicKey::from_hex(h))
        .map(|k| k.id())
        .collect()
}

/// Trusted compat DB signing keys (compatdb.rs; no-bottles 3.8): their own key set and key ids,
/// apart from `RELEASE_KEYS`, so DB pushes can be automated without the release key, and a leaked
/// DB key can only mis-set data choices among allowlisted values (never code, URLs, hashes, env).
/// Same formats as `RELEASE_KEYS`.
///
/// TODO (key ceremony): make the P-256 key pair, keep the private half only
/// in the login Keychain item `vmmate-compatdb` (account `vmmate`, base64 DER; signs with
/// `scripts/compatdb-sign.sh --sign`) and put its public half here. While this list is empty,
/// signed DB updates are off: `compatdb::load` returns `None` and `compatdb::refresh` makes no
/// request, so the app answers from the DB built into it.
pub const COMPATDB_KEYS: &[&str] = &[];

pub fn compatdb_keys() -> Vec<PublicKey> {
    COMPATDB_KEYS
        .iter()
        .filter_map(|h| PublicKey::from_hex(h))
        .collect()
}

/// Trusted licence signing keys: their own key set, never the update key. The everyday key and the
/// offline reserve key of 2026-12-29, public halves. With an empty list licensing stays off even with
/// `VMMATE_LICENCE=1`, because nobody could enter a valid key, and VMMate's own release does not
/// build (`vmmate-key`, store.rs).
pub const LICENCE_KEYS: &[&str] = &[
    // everyday
    "04a8ef45473383ab57df6fa74b834d38409661a4a2cef9e1786c0f8c981031e38fc6effa21cafd4e0e050084bebf7205fff58f66d79af2c640c1b0648cc93b068a",
    // reserve
    "0463832ea007d65355d07b55fe34a6e865b15fe0a375e7c1a0656fb570e0761bcbe393c6210e1f2cf99cc1f0bb7169adc753b3404e1f38b8a9b0564033b0f7bacd",
];

pub fn licence_keys() -> Vec<PublicKey> {
    LICENCE_KEYS
        .iter()
        .filter_map(|h| PublicKey::from_hex(h))
        .collect()
}

pub fn release_keys() -> Vec<PublicKey> {
    RELEASE_KEYS
        .iter()
        .filter_map(|h| PublicKey::from_hex(h))
        .collect()
}

/// A throwaway public key compiled into a test copy of the app (`VMMATE_UPDATE_TEST_BUILD_KEY`,
/// hex): the copy trusts only feeds signed with it, never the real one, and takes the feed's
/// address from `VMMATE_UPDATE_FEED`. Never in a release: that build stops.
const TEST_BUILD_KEY: Option<&str> = option_env!("VMMATE_UPDATE_TEST_BUILD_KEY");
pub(crate) const TEST_BUILD: bool = TEST_BUILD_KEY.is_some();
const _: () = assert!(
    test_key_allowed(
        TEST_BUILD_KEY,
        option_env!("VMMATE_RELEASE_BUILD").is_some()
            || option_env!("VMMATE_LICENSED_BUILD").is_some()
    ),
    "VMMATE_UPDATE_TEST_BUILD_KEY is for test copies only and has to be a public key in hex"
);

const fn test_key_allowed(key: Option<&str>, release: bool) -> bool {
    match key {
        None => true,
        Some(k) => !release && matches!(k.len(), 130 | 182),
    }
}

/// The keys this build checks its feed with: `RELEASE_KEYS`, or a test copy's own key alone.
pub fn feed_keys() -> Vec<PublicKey> {
    match TEST_BUILD_KEY {
        None => release_keys(),
        Some(k) => PublicKey::from_hex(k).into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use crate::crypto::{PublicKey, TestSigner};
    use crate::feed::tests::{FEED, NOW, envelope, expect, payload};
    use crate::feed::{self, FeedError, KeyTrust};
    use serde_json::json;

    const EVERYDAY_ID: &str = "c6ebe6c6a1400ee3";
    const RECOVERY_ID: &str = "eca8b221227c3848";

    #[test]
    fn every_listed_key_parses() {
        assert_eq!(super::release_keys().len(), super::RELEASE_KEYS.len());
        assert_eq!(
            super::RELEASE_KEYS.len(),
            2,
            "the everyday and the recovery key"
        );
        assert!(super::FEED_URL.starts_with("https://"));
        // the recovery key is a release key too, and not the only one
        let ids: Vec<String> = super::release_keys().iter().map(|k| k.id()).collect();
        let rev = super::revoker_ids();
        assert_eq!(rev.len(), super::REVOKER_KEYS.len());
        assert!(rev.iter().all(|r| ids.contains(r)));
        assert!(
            ids.iter().any(|i| !rev.contains(i)),
            "an everyday key besides the recovery key"
        );
        // the DB keys parse and are never release keys (their own ids)
        let db = super::compatdb_keys();
        assert_eq!(db.len(), super::COMPATDB_KEYS.len());
        assert!(db.iter().all(|k| !ids.contains(&k.id())));
        let db_ids: Vec<String> = db.iter().map(|k| k.id()).collect();
        let lic = super::licence_keys();
        assert_eq!(lic.len(), super::LICENCE_KEYS.len());
        assert!(
            lic.iter()
                .all(|k| !ids.contains(&k.id()) && !db_ids.contains(&k.id()))
        );
    }

    #[test]
    fn a_test_key_never_builds_into_a_release() {
        let key = super::RELEASE_KEYS[0];
        for release in [false, true] {
            assert!(super::test_key_allowed(None, release));
            assert_eq!(super::test_key_allowed(Some(key), release), !release);
            assert_eq!(
                super::test_key_allowed(Some(&key[..130]), release),
                !release
            );
            assert!(!super::test_key_allowed(Some(""), release));
        }
        assert_eq!(super::feed_keys(), super::release_keys());
    }

    /// The release signing keys of 2026-11-11: DER SubjectPublicKeyInfo of a P-256 point, two different
    /// keys, ids as computed outside the crate (sha256 of the 65-byte point, first 16 hex digits).
    #[test]
    fn release_keys_and_their_ids() {
        for h in super::RELEASE_KEYS.iter().chain(super::REVOKER_KEYS) {
            assert_eq!(h.len(), 182, "DER SPKI hex");
            assert!(h.starts_with("3059301306072a8648ce3d020106082a8648ce3d03010703420004"));
        }
        let k = super::release_keys();
        assert_eq!(k.len(), 2);
        assert_ne!(k[0], k[1]);
        assert_ne!(super::RELEASE_KEYS[0], super::RELEASE_KEYS[1]);
        assert_eq!(k[0].id(), EVERYDAY_ID);
        assert_eq!(k[1].id(), RECOVERY_ID);
        assert_eq!(
            k[0].id(),
            crate::sys::hex(&crate::sys::sha256(&k[0].0)[..8])
        );
        assert_eq!(super::REVOKER_KEYS, &[super::RELEASE_KEYS[1]]);
        assert_eq!(super::revoker_ids(), vec![RECOVERY_ID.to_string()]);
    }

    /// Both keys are points on P-256 (y² = x³ - 3x + b mod p, coordinates below p), checked here
    /// without the Security framework, so the Linux build checks the curve too (on macOS
    /// `PublicKey::from_hex` also hands each key to SecKeyCreateWithData).
    #[test]
    fn release_keys_are_on_p256() {
        type U = [u64; 4];
        const P: U = [
            0xffff_ffff_ffff_ffff,
            0x0000_0000_ffff_ffff,
            0x0000_0000_0000_0000,
            0xffff_ffff_0000_0001,
        ];
        const B: U = [
            0x3bce_3c3e_27d2_604b,
            0x651d_06b0_cc53_b0f6,
            0xb3eb_bd55_7698_86bc,
            0x5ac6_35d8_aa3a_93e7,
        ];
        fn from_be(b: &[u8]) -> U {
            let mut u = [0u64; 4];
            for (i, c) in b.chunks(8).enumerate() {
                u[3 - i] = u64::from_be_bytes(c.try_into().unwrap());
            }
            u
        }
        fn lt(a: &U, b: &U) -> bool {
            (0..4)
                .rev()
                .find(|&i| a[i] != b[i])
                .is_some_and(|i| a[i] < b[i])
        }
        fn sub(a: &U, b: &U) -> U {
            let mut r = [0u64; 4];
            let mut borrow = false;
            for i in 0..4 {
                let (d, b1) = a[i].overflowing_sub(b[i]);
                let (d, b2) = d.overflowing_sub(borrow as u64);
                r[i] = d;
                borrow = b1 || b2;
            }
            r
        }
        fn add(a: &U, b: &U) -> U {
            let mut r = [0u64; 4];
            let mut carry = false;
            for i in 0..4 {
                let (s, c1) = a[i].overflowing_add(b[i]);
                let (s, c2) = s.overflowing_add(carry as u64);
                r[i] = s;
                carry = c1 || c2;
            }
            if carry || !lt(&r, &P) { sub(&r, &P) } else { r }
        }
        fn mul(a: &U, b: &U) -> U {
            let mut r = [0u64; 4];
            for i in (0..256).rev() {
                r = add(&r, &r);
                if b[i / 64] >> (i % 64) & 1 == 1 {
                    r = add(&r, a);
                }
            }
            r
        }
        fn on_curve(point: &[u8; 65]) -> bool {
            let (x, y) = (from_be(&point[1..33]), from_be(&point[33..]));
            if point[0] != 4 || !lt(&x, &P) || !lt(&y, &P) {
                return false;
            }
            // y² + 3x = x³ + b, so only additions mod p are needed
            let three_x = add(&add(&x, &x), &x);
            add(&mul(&y, &y), &three_x) == add(&mul(&mul(&x, &x), &x), &B)
        }
        // the curve's generator is on it, a changed coordinate is not (checks the check)
        let g = PublicKey::from_hex(
            "046b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c2964fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
        )
        .unwrap();
        assert!(on_curve(&g.0));
        for k in super::release_keys() {
            assert!(on_curve(&k.0), "{k:?}");
            for i in [1, 33, 64] {
                let mut bad = k.0;
                bad[i] ^= 1;
                assert!(!on_curve(&bad), "{k:?} byte {i}");
            }
        }
    }

    /// A feed signed with a throwaway key is refused by the compiled-in keys, under its own key id
    /// (unknown key) and under each release key's id (bad signature).
    #[test]
    fn a_throwaway_key_is_refused() {
        let s = TestSigner::generate().unwrap();
        let text = payload().to_string();
        let env = envelope(&s, &text);
        let keys = super::release_keys();
        assert!(matches!(
            feed::verify(&env, &keys, &expect(), FEED, 0, NOW),
            Err(FeedError::UnknownKey(_))
        ));
        // the stand-in key itself verifies this feed, so only the key decides
        feed::verify(
            &env,
            std::slice::from_ref(&s.public),
            &expect(),
            FEED,
            0,
            NOW,
        )
        .unwrap();
        for id in [EVERYDAY_ID, RECOVERY_ID] {
            let mut e: serde_json::Value = serde_json::from_slice(&env).unwrap();
            e["key_id"] = json!(id);
            let forged = serde_json::to_vec(&e).unwrap();
            assert_eq!(
                feed::verify(&forged, &keys, &expect(), FEED, 0, NOW),
                Err(FeedError::BadSignature),
                "{id}"
            );
        }
    }

    /// Revocation, with the key trust the app builds (`lib.rs`: revokers = `revoker_ids()`): only
    /// the recovery key may sign a feed that names revoked keys.
    #[test]
    fn revocation_only_from_the_recovery_key() {
        let trust = KeyTrust {
            revokers: super::revoker_ids(),
            revoked: vec![],
        };
        assert!(!trust.revokers.iter().any(|r| r == EVERYDAY_ID));
        let mut p = payload();
        p["revoked_keys"] = json!([EVERYDAY_ID]);
        let text = p.to_string();
        // a key the app trusts for feeds but that is not the recovery key (here a throwaway one,
        // standing in for the everyday key, whose private half is not here)
        let s = TestSigner::generate().unwrap();
        assert_eq!(
            feed::verify_with(
                &envelope(&s, &text),
                std::slice::from_ref(&s.public),
                &trust,
                &expect(),
                FEED,
                0,
                NOW
            ),
            Err(FeedError::Malformed(
                "revoked_keys in a feed not signed by the recovery key".into()
            ))
        );
        // the real keys, through the non-macOS test verifier (it accepts the test signature of
        // any public key, so the revocation rules are what decides)
        #[cfg(not(target_os = "macos"))]
        {
            let keys = super::release_keys();
            let signed = |k: &PublicKey, text: &str| {
                let sig = crate::crypto::test_signature(k, crate::crypto::DOMAIN, text.as_bytes());
                serde_json::to_vec(&json!({
                    "vmmate_feed": 1, "key_id": k.id(),
                    "signature": crate::sys::hex(&sig), "payload": text
                }))
                .unwrap()
            };
            let run = |b: &[u8]| feed::verify_with(b, &keys, &trust, &expect(), FEED, 0, NOW);
            let f = run(&signed(&keys[1], &text)).unwrap();
            assert_eq!(f.key_id, RECOVERY_ID);
            assert_eq!(f.revoked_keys, vec![EVERYDAY_ID.to_string()]);
            let mut q = payload();
            q["revoked_keys"] = json!([RECOVERY_ID]);
            assert_eq!(
                run(&signed(&keys[0], &q.to_string())),
                Err(FeedError::Malformed(
                    "revoked_keys in a feed not signed by the recovery key".into()
                ))
            );
            assert!(
                run(&signed(&keys[1], &q.to_string())).is_err(),
                "revokes itself"
            );
            // without revoked_keys either key signs an ordinary feed
            for k in &keys {
                assert_eq!(
                    run(&signed(k, &payload().to_string())).unwrap().key_id,
                    k.id()
                );
            }
        }
    }

    /// The update host: https, on vmmate.com, a file at its root folder.
    #[test]
    fn default_feed_url_is_https_on_vmmate_com() {
        let u = super::DEFAULT_FEED_URL;
        let rest = u.strip_prefix("https://").expect("https");
        let host = rest.split('/').next().unwrap();
        assert_eq!(host, "updates.vmmate.com");
        assert!(host == "vmmate.com" || host.ends_with(".vmmate.com"));
        assert!(rest.ends_with("/appcast.json"));
        assert!(!u.contains(".invalid"));
        crate::feed::check_url(u, false).unwrap();
        // the compat DB sits next to the feed: same host
        assert_eq!(
            crate::feed::resolve(u, "compatdb.json", false).unwrap(),
            "https://updates.vmmate.com/compatdb.json"
        );
    }
}
