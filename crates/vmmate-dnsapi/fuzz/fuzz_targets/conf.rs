// SPDX-License-Identifier: LGPL-2.1-or-later
#![no_main]
use libfuzzer_sys::fuzz_target;
use vmmate_dnsapi::conf;

fuzz_target!(|data: &[u8]| {
    let c = conf::parse(data, Some("host.corp.example"));
    assert!(!c.servers.is_empty() && c.servers.len() <= conf::MAX_SERVERS);
    assert!(c.search.len() <= conf::MAX_SEARCH);
    assert!((1..=conf::MAX_TIMEOUT).contains(&c.timeout));
    assert!((1..=conf::MAX_ATTEMPTS).contains(&c.attempts));
    assert!(c.servers.iter().all(|s| s.port() == 53));
});
