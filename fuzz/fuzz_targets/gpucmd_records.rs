//! vmmate-gpucmd's record decoder (what the executor parses from a ring a producer fills): any
//! bytes, and records under opcode op::TIMESTAMP (Ext::Timestamp) with a fuzzed
//! payload; a decoded record re-encodes to the same bytes. The clock answer reader takes any words.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::cmd::{RECORD_HEADER, op, timestamp};
use vmmate_gpucmd::{decode_any_record, encode_record};

fn check(rec: &[u8]) {
    if let Ok(a) = decode_any_record(rec) {
        let again = encode_record(&a);
        let b = decode_any_record(&again).expect("a re-encoded record decodes");
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "re-encoding changed the record"
        );
    }
}

fuzz_target!(|data: &[u8]| {
    check(data);
    if let Some((&flags, payload)) = data.split_first() {
        for opcode in [op::TIMESTAMP, op::PERSIST_PASS, op::CB_SLAB] {
            let len = (RECORD_HEADER + payload.len()) as u32;
            let mut rec = Vec::with_capacity(len as usize);
            rec.extend_from_slice(&len.to_le_bytes());
            rec.extend_from_slice(&opcode.to_le_bytes());
            rec.extend_from_slice(&u16::from(flags & 3).to_le_bytes());
            rec.extend_from_slice(payload);
            check(&rec);
        }
    }
    if let Some(w) = data.first_chunk::<36>() {
        let word = |i: usize| u64::from_le_bytes(w[i * 8..i * 8 + 8].try_into().unwrap());
        let target = u32::from_le_bytes(w[32..36].try_into().unwrap());
        let words = [word(0), word(1), word(2), word(3)];
        if let Some(c) = timestamp::read_clock(words, target) {
            assert_eq!(timestamp::clock_words(c, target), words);
        }
        let _ = timestamp::answer_tag(target);
    }
});
