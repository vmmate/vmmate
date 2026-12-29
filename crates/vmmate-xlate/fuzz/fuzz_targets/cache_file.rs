#![no_main]
//! A cache file and its record on any bytes: unseal never panics and only accepts what seal made;
//! a decoded record re-encodes to the same bytes and validates without a panic; any payload seals
//! and unseals to itself.

use libfuzzer_sys::fuzz_target;
use vmmate_xlate::cache::{seal, unseal};
use vmmate_xlate::record::{Limits, ShaderRecord};

const SECRET: [u8; 32] = [0x5e; 32];
const KEY: [u8; 32] = [0xed; 32];
const LIMITS: Limits = Limits {
    uavs: 32,
    raw_uavs: 16,
    max_vertex_attributes: 31,
    max_threads_per_group: 1024,
    max_gs_vertices: 256,
    texture_types: &[2, 3, 4, 5, 6, 7, 9],
};

/// Translation phases 1-3 as a C/C++ preprocessor runs them, written independently of plain_msl's
/// scan: line ends (CRLF and lone CR become LF), trigraphs, line splices, then comments (a block
/// comment is one space, a line comment ends at LF; string literals are ignored here, the caller
/// asserts none survive).
fn preprocessed(s: &str) -> String {
    let mut t = s.replace("\r\n", "\n").replace('\r', "\n");
    for (tri, c) in [
        ("??=", "#"),
        ("??/", "\\"),
        ("??'", "^"),
        ("??(", "["),
        ("??)", "]"),
        ("??!", "|"),
        ("??<", "{"),
        ("??>", "}"),
        ("??-", "~"),
    ] {
        t = t.replace(tri, c);
    }
    let t = t.replace("\\\n", "");
    let mut out = String::new();
    let mut rest = t.as_str();
    loop {
        let block = rest.find("/*");
        let line = rest.find("//");
        match (block, line) {
            (None, None) => {
                out.push_str(rest);
                return out;
            }
            (Some(b), l) if l.is_none_or(|l| b < l) => {
                out.push_str(&rest[..b]);
                out.push(' ');
                rest = rest[b + 2..]
                    .find("*/")
                    .map_or("", |e| &rest[b + 2 + e + 2..]);
            }
            (_, Some(l)) => {
                out.push_str(&rest[..l]);
                rest = rest[l..].find('\n').map_or("", |n| &rest[l + n..]);
            }
            (Some(_), None) => unreachable!(),
        }
    }
}

fuzz_target!(|data: &[u8]| {
    // MSL from a forged record: never a panic, and nothing with a directive outside the allowlist
    let text = String::from_utf8_lossy(data);
    if vmmate_xlate::record::plain_msl(&text) {
        // no splice, no lone line end, and every line a preprocessor would read as a directive is
        // one of the translators' headers
        let code = preprocessed(&text);
        for t in [
            "\\",
            "\"",
            "'",
            "_Pragma",
            "__pragma",
            "__has_include",
            "%:",
        ] {
            assert!(!code.contains(t), "{t:?} in {code:?}");
        }
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        assert!(
            !code.split(|c: char| !word(c)).any(|w| w == "import"),
            "{code:?}"
        );
        for line in code.split('\n') {
            if line.trim_start().starts_with('#') {
                assert!(
                    vmmate_xlate::record::MSL_DIRECTIVES.contains(&line),
                    "{line:?}"
                );
            }
        }
    }
    if let Ok(p) = unseal(&SECRET, &KEY, data) {
        assert_eq!(seal(&SECRET, &KEY, p), data, "only a sealed file unseals");
    }
    let decoded = ShaderRecord::decode(data);
    if let Some(r) = &decoded {
        assert_eq!(r.encode(), data);
        let _ = r.validate(&LIMITS);
    }
    if data.len() <= vmmate_xlate::cache::MAX_PAYLOAD {
        let f = seal(&SECRET, &KEY, data);
        assert_eq!(unseal(&SECRET, &KEY, &f), Ok(data));
        assert_eq!(unseal(&[0; 32], &KEY, &f).is_ok(), false);
    }
});
