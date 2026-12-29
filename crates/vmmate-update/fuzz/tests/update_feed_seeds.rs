//! Every seed through the update_feed body (the code the fuzz target runs), on stable:
//! `cargo test --manifest-path crates/vmmate-update/fuzz/Cargo.toml`. The signed seeds must pass
//! every payload check behind the stand-in signature, or the fuzzer starts from nothing. No test
//! harness (Cargo.toml): with one, src/feed.rs's own unit tests would build here against the
//! stand-ins; they run in the crate.

include!("../../tests/fuzz_bodies/update_feed.rs");

fn seed(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("seeds/update_feed")
        .join(name);
    std::fs::read(&p)
        .unwrap_or_else(|e| panic!("{}: {e} (run seeds/gen-update-seeds.py)", p.display()))
}

fn main() {
    every_seed_runs();
    signed_seeds_pass_the_payload_checks();
    the_other_parts_have_seeds();
    println!("update_feed seeds: ok");
}

fn every_seed_runs() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds/update_feed");
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        run(&std::fs::read(e.unwrap().path()).unwrap());
        n += 1;
    }
    assert_eq!(n, 10);
}

fn signed_seeds_pass_the_payload_checks() {
    for (name, revoker) in [
        ("signed", false),
        ("signed-revokes", true),
        ("signed-loopback", false),
        ("signed-floor", false),
    ] {
        let b = seed(name);
        let (sel, rest) = (b[0], &b[1..]);
        assert_eq!(sel & 3, 1, "{name}");
        let trust = signed::KeyTrust {
            revokers: if revoker {
                vec![FUZZ_KEY_ID.into()]
            } else {
                vec![]
            },
            revoked: vec![],
        };
        let e = signed::Expect {
            product: keys::PRODUCT.into(),
            channel: keys::CHANNEL.into(),
            bundle_id: keys::BUNDLE_ID.into(),
            team_id: keys::TEAM_ID.into(),
            allow_loopback_http: sel & 4 != 0,
        };
        let floor = u64::from(sel >> 5) * 1_000_000;
        let f = signed::verify_with(rest, &[crypto::PublicKey], &trust, &e, FEED, floor, NOW)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(f.release.version.build, 202_611_011_200, "{name}");
        // the same bytes are refused once the key is revoked, and by the real keys
        let revoked = signed::KeyTrust {
            revoked: vec![FUZZ_KEY_ID.into()],
            ..trust
        };
        assert!(
            signed::verify_with(rest, &[crypto::PublicKey], &revoked, &e, FEED, floor, NOW)
                .is_err()
        );
    }
}

fn the_other_parts_have_seeds() {
    assert!(RealKey::from_hex(std::str::from_utf8(&seed("key")[1..]).unwrap()).is_some());
    let u = seed("urls");
    let (a, b) = std::str::from_utf8(&u[1..])
        .unwrap()
        .split_once('\n')
        .unwrap();
    assert_eq!(
        real::resolve(a, b, false).unwrap(),
        "https://updates.vmmate.com/vmmate-0.2.0.zip"
    );
    let v = seed("versions");
    let (s, b) = std::str::from_utf8(&v[1..])
        .unwrap()
        .split_once(' ')
        .unwrap();
    assert!(AppVersion::parse(s, b).is_some());
    let r = seed("real-key");
    assert!(matches!(
        real::verify_with(
            &r[1..],
            &keys::release_keys(),
            &KeyTrust::default(),
            &expect(false),
            FEED,
            0,
            NOW
        ),
        Err(real::FeedError::BadSignature)
    ));
}
