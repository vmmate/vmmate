#![no_main]
//! tls's ClientHello parser on any bytes (U4, the relay's SNI check): never a panic; a record it
//! sizes fits the largest TLS fragment, and a name it returns is a DNS name of at most 255 bytes.

use libfuzzer_sys::fuzz_target;
use vmmate_urlbroker::tls::{MAX_FRAGMENT, RECORD_HEADER, record_len, server_name};

fuzz_target!(|data: &[u8]| {
    let _ = server_name(data);
    let Some(n) = record_len(data) else {
        return;
    };
    assert!(n > RECORD_HEADER && n <= RECORD_HEADER + MAX_FRAGMENT);
    let Some(record) = data.get(..n) else {
        return;
    };
    if let Ok(name) = server_name(record) {
        assert!(!name.is_empty() && name.len() <= 255, "{name:?}");
        assert!(
            name.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.'),
            "{name:?}"
        );
    }
});
