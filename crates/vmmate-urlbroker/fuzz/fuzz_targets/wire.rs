#![no_main]
//! wire::parse_request on any line: never a panic; the logged opener name stays short and safe.

use libfuzzer_sys::fuzz_target;
use vmmate_urlbroker::url::parse;
use vmmate_urlbroker::wire::{MAX_FROM, parse_request};

fuzz_target!(|data: &[u8]| {
    let Some(r) = parse_request(data) else {
        return;
    };
    assert!(!r.from.is_empty() && r.from.len() <= MAX_FROM);
    assert!(r.from.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_ ".contains(&b)));
    let _ = parse(&r.url);
});
