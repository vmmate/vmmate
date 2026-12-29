//! The record decoder on generated inputs (Ext::Timestamp records with any payload, any bytes), the
//! same checks as fuzz/fuzz_targets/gpucmd_records.rs, for the targets libFuzzer does not run on: i686
//! under wine32 (usize is 32 bits) and aarch64 under qemu. `GPUCMD_REPLAY=<dir>` also replays a corpus.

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

fn one(data: &[u8]) {
    check(data);
    if let Some((&flags, payload)) = data.split_first() {
        let len = (RECORD_HEADER + payload.len()) as u32;
        let mut rec = Vec::new();
        rec.extend_from_slice(&len.to_le_bytes());
        rec.extend_from_slice(&op::TIMESTAMP.to_le_bytes());
        rec.extend_from_slice(&u16::from(flags & 3).to_le_bytes());
        rec.extend_from_slice(payload);
        check(&rec);
        // a lying length word
        rec[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        check(&rec);
    }
    if let Some(w) = data.first_chunk::<36>() {
        let word = |i: usize| u64::from_le_bytes(w[i * 8..i * 8 + 8].try_into().unwrap());
        let target = u32::from_le_bytes(w[32..36].try_into().unwrap());
        let words = [word(0), word(1), word(2), word(3)];
        if let Some(c) = timestamp::read_clock(words, target) {
            assert_eq!(timestamp::clock_words(c, target), words);
        }
    }
}

#[test]
fn timestamp_records_survive_any_bytes() {
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut buf = Vec::new();
    for i in 0..200_000u32 {
        let n = (next() % 48) as usize;
        buf.clear();
        buf.extend((0..n).map(|_| next() as u8));
        if i % 4 == 0 && n >= 4 {
            // edge words: 0, 1, all ones, the top bit
            let e = [0u32, 1, u32::MAX, 1 << 31][(next() % 4) as usize];
            buf[..4].copy_from_slice(&e.to_le_bytes());
        }
        one(&buf);
    }
    if let Ok(dir) = std::env::var("GPUCMD_REPLAY") {
        let mut n = 0;
        for e in std::fs::read_dir(dir).expect("corpus dir") {
            one(&std::fs::read(e.expect("entry").path()).expect("read"));
            n += 1;
        }
        eprintln!("replayed {n} corpus inputs");
    }
}
