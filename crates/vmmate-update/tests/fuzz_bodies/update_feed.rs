// The update_feed fuzz entry point, shared by fuzz/fuzz_targets/update_feed.rs (libFuzzer) and
// fuzz/tests/update_feed_seeds.rs (every seed on stable), so both run the same code.
//
// The first byte picks the part (bits 0-1), loopback test transports (bit 2), whether the signing
// key may revoke (bit 3), whether it is already revoked (bit 4) and the replay floor (bits 5-7,
// millions of seconds); the rest is the input.
//   0  the real crate: feed::verify_with and compatdb::verify against the keys compiled into the
//      app. Nothing the fuzzer makes may verify.
//   1  src/feed.rs itself, compiled here against a stand-in key (`crypto` below) that accepts one
//      fixed signature, so every payload check behind the signature runs: product, channel,
//      sequence, replay floor and clock skew, validity, release fields, revocation, the archive
//      URL. A feed it accepts must satisfy them all.
//   2  feed::check_url and resolve (the real crate), PublicKey::from_hex.
//   3  version strings: parse_short, parse_build, AppVersion order.
use vmmate_update::compatdb::{self, Against};
use vmmate_update::feed::{self as real, Expect, KeyTrust};
use vmmate_update::{AppVersion, PublicKey as RealKey, keys};

/// src/feed.rs, unchanged, built against the modules below instead of the crate's.
#[allow(dead_code, reason = "only the verifier's entry points are fuzzed")]
#[path = "../../src/feed.rs"]
mod signed;

/// What src/feed.rs needs of the crate's `sys` (hex, versions): the crate's own code.
mod sys {
    #[allow(unused_imports, reason = "hex: src/feed.rs's unit tests")]
    pub use vmmate_update::sys::{hex, parse_major_minor, unhex};
}

/// src/feed.rs's `crate::version`: the crate's own code.
mod version {
    pub use vmmate_update::version::{AppVersion, build_day, parse_build, parse_short};
}

/// The stand-in key: verifies exactly [`FUZZ_SIG`] (hex in the envelope), over anything.
mod crypto {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PublicKey;

    impl PublicKey {
        pub fn id(&self) -> String {
            super::FUZZ_KEY_ID.into()
        }

        pub fn verify(&self, _payload: &[u8], sig: &[u8]) -> bool {
            sig == super::FUZZ_SIG
        }
    }

    /// Cargo builds test targets with cfg(test), so src/feed.rs's own unit tests compile here
    /// too (the seed checks run without a harness, so they never run here): their signer.
    #[cfg(test)]
    pub struct TestSigner {
        pub public: PublicKey,
    }

    #[cfg(test)]
    #[allow(dead_code, reason = "called only by those unit tests")]
    impl TestSigner {
        pub fn generate() -> Option<TestSigner> {
            Some(TestSigner { public: PublicKey })
        }

        pub fn sign(&self, _payload: &[u8]) -> Vec<u8> {
            super::FUZZ_SIG.to_vec()
        }
    }
}

const FUZZ_KEY_ID: &str = "f022f022f022f022";
const FUZZ_SIG: &[u8] = b"fuzz";
/// 2026-10-15: the seeds' feeds are valid at this time.
const NOW: u64 = 1_792_000_000;
const FEED: &str = keys::DEFAULT_FEED_URL;

fn expect(loopback: bool) -> Expect {
    Expect {
        product: keys::PRODUCT.into(),
        channel: keys::CHANNEL.into(),
        bundle_id: keys::BUNDLE_ID.into(),
        team_id: keys::TEAM_ID.into(),
        allow_loopback_http: loopback,
    }
}

pub fn run(data: &[u8]) {
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    let loopback = sel & 4 != 0;
    let floor = u64::from(sel >> 5) * 1_000_000;
    let text = String::from_utf8_lossy(rest);
    match sel & 3 {
        0 => {
            let trust = KeyTrust {
                revokers: keys::revoker_ids(),
                revoked: if sel & 0x10 != 0 { keys::revoker_ids() } else { vec![] },
            };
            let r = real::verify_with(rest, &keys::release_keys(), &trust, &expect(loopback), FEED, floor, NOW);
            assert!(r.is_err(), "a fuzzed feed verified against a release key");
            let a = Against {
                product: keys::PRODUCT,
                channel: keys::CHANNEL,
                built_in: 1,
                floor,
                app_build: 202_611_010_000,
                now: NOW,
                revoked: &trust.revoked,
            };
            let mut ks = keys::compatdb_keys();
            ks.extend(keys::release_keys());
            assert!(compatdb::verify(rest, &ks, &a).is_err(), "a fuzzed compat DB verified");
        }
        1 => {
            let trust = signed::KeyTrust {
                revokers: if sel & 8 != 0 { vec![FUZZ_KEY_ID.into()] } else { vec![] },
                revoked: if sel & 0x10 != 0 { vec![FUZZ_KEY_ID.into()] } else { vec![] },
            };
            let e = signed::Expect {
                product: keys::PRODUCT.into(),
                channel: keys::CHANNEL.into(),
                bundle_id: keys::BUNDLE_ID.into(),
                team_id: keys::TEAM_ID.into(),
                allow_loopback_http: loopback,
            };
            let Ok(f) = signed::verify_with(rest, &[crypto::PublicKey], &trust, &e, FEED, floor, NOW) else {
                return;
            };
            assert!(sel & 0x10 == 0, "a revoked key's feed verified");
            assert_eq!(f.key_id, FUZZ_KEY_ID);
            assert!(f.sequence > 0 && f.sequence >= floor && f.sequence <= NOW + signed::MAX_SKEW_S);
            assert!(f.issued_at <= NOW + signed::MAX_SKEW_S && f.expires_at > NOW);
            assert!(f.expires_at > f.issued_at && f.expires_at - f.issued_at <= signed::MAX_VALIDITY_S);
            assert!(f.revoked_keys.len() <= signed::MAX_REVOKED);
            assert!(f.revoked_keys.is_empty() || (sel & 8 != 0 && !f.revoked_keys.iter().any(|k| k == FUZZ_KEY_ID)));
            assert!(f.security_build <= f.release.version.build);
            assert!(f.earlier.len() <= signed::MAX_EARLIER);
            let mut newer: Option<&signed::Release> = None;
            for r in std::iter::once(&f.release).chain(&f.earlier) {
                assert!(newer.is_none_or(|n| n.version.newer_than(&r.version)));
                newer = Some(r);
                assert!(r.size > 0 && r.size <= signed::MAX_ARCHIVE_BYTES);
                assert!(r.installed_size >= r.size && r.installed_size <= signed::MAX_INSTALLED_BYTES);
                assert!(r.bundle_id == keys::BUNDLE_ID && r.team_id == keys::TEAM_ID);
                assert!(r.notes.chars().count() <= 2000);
                real::check_url(&r.url, loopback).unwrap();
            }
            let current = AppVersion::parse("0.1.0", "202601010000").unwrap();
            for o in f.offers(&current, (27, 0)) {
                assert!(o.version.newer_than(&current) && o.min_macos <= (27, 0));
            }
        }
        2 => {
            let (a, b) = text.split_once('\n').unwrap_or((&text, ""));
            if real::check_url(a, loopback).is_ok() {
                assert!(a.len() <= 2048 && !a.contains('@'), "{a:?}");
                if let Ok(u) = real::resolve(a, b, loopback) {
                    real::check_url(&u, loopback).unwrap();
                }
            }
            if let Ok(u) = real::resolve(FEED, a, false) {
                real::check_url(&u, false).unwrap();
            }
            let _ = compatdb::url(a);
            if let Some(k) = RealKey::from_hex(a) {
                assert_eq!(k.id().len(), 16);
                assert_eq!(RealKey::from_hex(&k.hex()), Some(k));
            }
        }
        _ => {
            let (a, b) = text.split_once(' ').unwrap_or((&text, ""));
            let _ = version::parse_short(a);
            let _ = version::parse_build(b);
            if let (Some(x), Some(y)) = (AppVersion::parse(a, b), AppVersion::parse(b, a)) {
                assert!(!(x.newer_than(&y) && y.newer_than(&x)));
                assert!(!x.newer_than(&x));
            }
        }
    }
}
