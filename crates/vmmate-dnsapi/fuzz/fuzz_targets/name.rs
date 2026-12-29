// SPDX-License-Identifier: LGPL-2.1-or-later
#![no_main]
use libfuzzer_sys::fuzz_target;
use vmmate_dnsapi::wire;

fuzz_target!(|data: &[u8]| {
    let Ok(n) = wire::encode_name(data) else { return };
    assert!(n.len() <= wire::MAX_NAME && n.last() == Some(&0));
    let mut msg = vec![0u8; wire::HEADER_LEN];
    msg.extend_from_slice(&n);
    let (back, next) = wire::read_name(&msg, wire::HEADER_LEN).expect("an encoded name reads back");
    assert_eq!(next, msg.len());
    assert_eq!(back, n.to_ascii_lowercase());
});
