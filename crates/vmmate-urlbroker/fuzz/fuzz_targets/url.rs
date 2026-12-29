#![no_main]
//! url::parse on any bytes: never a panic; what it accepts is https, printable ASCII, and re-parses
//! to the same URL; the policy and the loopback extraction take it without a panic. The test
//! profile's page parser (U3) accepts only http://127.0.0.1:<its port>/..., which re-parses too.

use libfuzzer_sys::fuzz_target;
use vmmate_urlbroker::launchers::by_vendor;
use vmmate_urlbroker::policy::{Profile, decide, loopback_port};
use vmmate_urlbroker::url::{parse, parse_test_page, scheme_of};

fuzz_target!(|data: &[u8]| {
    let _ = scheme_of(data);
    if let Ok(t) = parse_test_page(data, 47820) {
        let s = t.to_open();
        assert!(s.starts_with("http://127.0.0.1:47820/"), "{s:?}");
        assert!(s.bytes().all(|b| b.is_ascii_graphic()), "{s:?}");
        assert_eq!(parse_test_page(s.as_bytes(), 47820).as_ref(), Ok(&t));
        assert!(parse(s.as_bytes()).is_err());
        if let Some(l) = loopback_port(&t, &[], &["/callback/"]) {
            assert!(l.port >= 1024);
        }
    }
    let Ok(u) = parse(data) else {
        return;
    };
    let s = u.to_open();
    assert!(s.starts_with("https://"));
    assert!(s.bytes().all(|b| b.is_ascii_graphic()), "{s:?}");
    let again = parse(s.as_bytes()).expect("the rebuilt URL parses");
    assert_eq!(again, u, "{s:?}");
    assert_eq!(again.to_open(), s);
    let _ = u.param_names();
    let launcher = by_vendor("battlenet").unwrap();
    let p = Profile {
        launcher,
        hosts: &["battle.net", "blizzard.com"],
    };
    let _ = decide(Some(&p), &u);
    if let Some(l) = loopback_port(&u, launcher.loopback_aliases, launcher.callback_paths) {
        assert!(l.port >= 1024 && (l.v4 || l.v6));
    }
});
