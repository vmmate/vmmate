//! One fuzz input through every reader of untrusted cache bytes (the store's file check, the
//! entry and manifest decoders) and through the disassembler; shared by the cargo-fuzz targets and
//! examples/fuzz_mutate.rs (i686 under wine32).

/// The `cache` target: the first 33 bytes pick the kind and the expected key, the rest is a file.
pub fn cache(data: &[u8]) {
    let (kind, key, file) = match data {
        [k, rest @ ..] if rest.len() >= 32 => {
            let key: super::key::Key = rest[..32].try_into().unwrap_or([0; 32]);
            (k & 3, key, &rest[32..])
        }
        _ => (1, [0; 32], data),
    };
    if let Some(p) = super::store::check(file, kind, &key) {
        let _ = super::store::decode_entry(&p);
        let _ = super::store::decode_manifest(&p);
    }
    if let Some(e) = super::store::decode_entry(file) {
        assert_eq!(
            super::store::decode_entry(&super::store::encode_entry(&e)),
            Some(e)
        );
    }
    if let Some(m) = super::store::decode_manifest(file) {
        assert_eq!(
            super::store::decode_manifest(&super::store::encode_manifest(&m)),
            Some(m)
        );
    }
}

/// The `disasm` target.
pub fn disasm(data: &[u8]) {
    if let Some(t) = crate::disasm::disassemble(data) {
        assert!(t.ends_with(b"\n"));
    }
}
