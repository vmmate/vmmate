// SPDX-License-Identifier: LGPL-2.1-or-later
#![no_main]
use libfuzzer_sys::fuzz_target;
use vmmate_dnsapi::wire;

fuzz_target!(|data: &[u8]| {
    let qname = wire::encode_name(b"www.example.com").unwrap_or_default();
    let mut q = wire::encode_query(u16::from_be_bytes([data.first().copied().unwrap_or(0), data.get(1).copied().unwrap_or(0)]), &qname, 1, true);
    if data.len() >= 4 {
        q[0] = data[0];
        q[1] = data[1];
    }
    let _ = wire::header(data);
    let ok = wire::answers(data, &q);
    if ok {
        assert_eq!(wire::header(data).map(|h| h.id), wire::header(&q).map(|h| h.id));
    }
    if let Some((h, rrs)) = wire::walk(data) {
        assert!(rrs.len() == usize::from(h.ancount) + usize::from(h.nscount) + usize::from(h.arcount));
        for rr in rrs {
            assert!(rr.rdata.end <= data.len());
            assert!(rr.name.len() <= wire::MAX_NAME);
        }
    }
    for size in [data.len() / 2, data.len().saturating_sub(1)] {
        if let Some(c) = wire::cut(data, size) {
            assert!(c.len() <= size && wire::header(&c).is_some_and(|h| h.tc));
            assert!(wire::walk(&c).is_some(), "a cut message walks");
        }
    }
    for off in 0..data.len().min(512) {
        if let Some((n, next)) = wire::read_name(data, off) {
            assert!(n.len() <= wire::MAX_NAME && next <= data.len() && next > off);
        }
    }
});
