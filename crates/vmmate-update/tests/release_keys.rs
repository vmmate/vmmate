//! The keys a shipped app trusts, checked against the library as a release build compiles it: an
//! integration test links the crate without `cfg(test)`, so a test-only or stand-in key that a
//! non-test build would carry, or a missing release key, fails here. The hex is the release keys'
//! public halves of 2026-11-11 exactly as handed over (`everyday <hex>`, `recovery <hex>`).

use vmmate_update::keys;

const EVERYDAY: &str = "3059301306072a8648ce3d020106082a8648ce3d030107034200044644b1eb4939e1a0c1a6a8d196c3795ca00e8da6da887471af1b8150e4c5a88e8a036e7b5aec553d7f28ca5c460c78b2825795a034b1cc0c485bd568acc3fb31";
const RECOVERY: &str = "3059301306072a8648ce3d020106082a8648ce3d030107034200041cf2e87758fdf8067ef3d637d2708dc832f7f529c5ea458bcca5cc3f469627a40cde331dc2ef30522a50440a8294f6b47dcf33c1b85c0ba32847652dec547154";

#[test]
fn a_release_build_trusts_exactly_the_release_keys() {
    assert_eq!(keys::RELEASE_KEYS, &[EVERYDAY, RECOVERY]);
    assert_eq!(keys::REVOKER_KEYS, &[RECOVERY]);
    let ids: Vec<String> = keys::release_keys().iter().map(|k| k.id()).collect();
    assert_eq!(ids, ["c6ebe6c6a1400ee3", "eca8b221227c3848"]);
    assert_eq!(keys::revoker_ids(), ["eca8b221227c3848"]);
}

/// The licence keys' public halves of 2026-12-29, everyday then reserve, exactly as handed over, and
/// their ids, computed outside the crate (sha256 of the 65-byte point, first 16 hex digits).
const LICENCE: &[(&str, &str)] = &[
    (
        "04a8ef45473383ab57df6fa74b834d38409661a4a2cef9e1786c0f8c981031e38fc6effa21cafd4e0e050084bebf7205fff58f66d79af2c640c1b0648cc93b068a",
        "1583a0600963abd8",
    ),
    (
        "0463832ea007d65355d07b55fe34a6e865b15fe0a375e7c1a0656fb570e0761bcbe393c6210e1f2cf99cc1f0bb7169adc753b3404e1f38b8a9b0564033b0f7bacd",
        "a0a0352d3cab071d",
    ),
];

#[test]
fn a_release_build_trusts_exactly_the_licence_keys() {
    let hex: Vec<&str> = LICENCE.iter().map(|k| k.0).collect();
    assert_eq!(keys::LICENCE_KEYS, hex);
    let ids: Vec<String> = keys::licence_keys().iter().map(|k| k.id()).collect();
    let want: Vec<&str> = LICENCE.iter().map(|k| k.1).collect();
    assert_eq!(ids, want);
}

/// The scripts that sign and upload feeds (scripts/package.sh feed, scripts/feed-upload-r2.sh) read
/// keys.rs as text through scripts/release/keys_rs.py: it must list exactly what the compiler does, in
/// order, so a quoted hex string in a comment or a gated entry cannot make them disagree.
#[test]
fn the_scripts_read_exactly_the_compiled_keys() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let spki = |h: &str| {
        let h = h.to_ascii_lowercase();
        if h.len() == 130 {
            format!("3059301306072a8648ce3d020106082a8648ce3d030107034200{h}")
        } else {
            h
        }
    };
    for (name, compiled) in [
        ("RELEASE_KEYS", keys::RELEASE_KEYS),
        ("REVOKER_KEYS", keys::REVOKER_KEYS),
        ("LICENCE_KEYS", keys::LICENCE_KEYS),
    ] {
        let out = std::process::Command::new("python3")
            .arg("-I")
            .arg(root.join("scripts/release/keys_rs.py"))
            .arg(root.join("crates/vmmate-update/src/keys.rs"))
            .arg(name)
            .output()
            .expect("python3 runs scripts/release/keys_rs.py");
        assert!(out.status.success(), "{name}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let read: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        let want: Vec<String> = compiled.iter().map(|h| spki(h)).collect();
        assert_eq!(read, want, "{name}");
    }
}

/// Nothing outside keys.rs's tests module may depend on cfg or a feature: a key list gated on
/// `not(debug_assertions)`, a target or a feature would ship without this test ever seeing it.
#[test]
fn keys_rs_has_no_cfg_outside_its_tests() {
    let src = include_str!("../src/keys.rs");
    let marker = "\n#[cfg(test)]\nmod tests {\n";
    assert_eq!(src.matches(marker).count(), 1, "one tests module");
    let (code, tests) = src.split_once(marker).unwrap();
    for (n, line) in code.lines().enumerate() {
        let code_part = line.split("//").next().unwrap();
        for word in ["cfg", "feature"] {
            assert!(
                !code_part.contains(word),
                "keys.rs:{}: {word} outside the tests module: {line}",
                n + 1
            );
        }
    }
    let lines: Vec<&str> = tests.lines().collect();
    assert_eq!(
        lines.iter().rev().find(|l| !l.is_empty()),
        Some(&"}"),
        "the tests module ends the file"
    );
    for l in &lines {
        assert!(
            l.is_empty() || l.starts_with(' ') || *l == "}",
            "keys.rs: an item after the tests module: {l}"
        );
    }
}
