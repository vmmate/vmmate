// The psolib fuzz entry point, shared by fuzz/fuzz_targets/psolib.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_d3d12::psolib::{Blob, Key, MAGIC, VERSION, tag};

/// A parsed blob re-encodes to exactly its bytes.
fn check(bytes: &[u8], key: &Key) {
    assert!(Blob::parse(bytes, None).is_err());
    if let Ok(b) = Blob::parse(bytes, Some(key)) {
        assert_eq!(b.encoded_len(), bytes.len());
        assert_eq!(b.encode(Some(key)), bytes);
        for (i, e) in b.entries().iter().enumerate() {
            assert_eq!(b.find(&e.name), Some(i));
        }
    }
}

pub fn run(data: &[u8]) {
    let key = Key::from_bytes([0x5a; 32]);
    // arbitrary bytes: refused before the tag unless the fuzzer forges HMAC-SHA256
    check(data, &key);
    // the same bytes as the entry count and entries of a blob with a valid tag, so every
    // check after the tag is reached
    let mut b = MAGIC.to_vec();
    b.extend_from_slice(&VERSION.to_le_bytes());
    b.extend_from_slice(data);
    let t = tag(&key, &b);
    b.extend_from_slice(&t);
    check(&b, &key);
}
