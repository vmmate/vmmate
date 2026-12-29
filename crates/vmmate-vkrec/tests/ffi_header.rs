// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-vkrec/LICENSE)
//! glue/vmmate_vkrec.h against the Rust side: the host struct's field order and size, and the exported
//! names, so the C glue and the staticlibs cannot drift apart.

const HEADER: &str = include_str!("../glue/vmmate_vkrec.h");
const PE: &str = include_str!("../src/pe.rs");
const UNIX: &str = include_str!("../src/unix.rs");

/// The field names of C struct `name` (function pointers and one-per-line declarations).
fn c_fields(name: &str) -> Vec<String> {
    let start = HEADER
        .find(&format!("struct {name}\n{{"))
        .expect("struct in the header");
    let body = &HEADER[start..];
    let mut body = body[body.find('{').unwrap() + 1..body.find("};").unwrap()].to_string();
    while let Some(a) = body.find("/*") {
        let b = a + body[a..].find("*/").unwrap() + 2;
        body.replace_range(a..b, " ");
    }
    body.split(';')
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .map(|s| match s.find("(*") {
            Some(fp) => s[fp + 2..fp + s[fp..].find(')').unwrap()]
                .trim()
                .to_string(),
            None => s[s.rfind([' ', '*']).unwrap() + 1..].to_string(),
        })
        .collect()
}

/// The field names of Rust struct `name` in `src`.
fn rust_fields(src: &str, name: &str) -> Vec<String> {
    let start = src
        .find(&format!("pub struct {name} {{"))
        .expect("struct in the source");
    let body = &src[start..];
    let body = &body[body.find('{').unwrap() + 1..body.find("\n}").unwrap()];
    body.lines()
        .filter_map(|l| l.trim().strip_prefix("pub "))
        .map(|l| l.split(':').next().unwrap().trim().to_string())
        .collect()
}

#[test]
fn host_matches_the_header() {
    let c = c_fields("vmmate_vkrec_host");
    assert_eq!(c, rust_fields(PE, "CHost"));
    assert_eq!(
        c,
        [
            "alloc",
            "free",
            "unix_call",
            "log",
            "now_ms",
            "state_offset",
            "pool_list_offset",
            "pool_link_offset",
            "replay_id",
            "unix_count"
        ]
    );
    // five pointers, three u64, two u32: 72 bytes on every 64-bit target
    #[cfg(feature = "pe")]
    assert_eq!(core::mem::size_of::<vmmate_vkrec::pe::CHost>(), 72);
}

#[test]
fn every_declared_name_is_exported() {
    let declared: Vec<&str> = HEADER
        .lines()
        .filter(|l| l.starts_with("extern "))
        .map(|l| {
            let end = l.find('(').unwrap_or(l.len() - 1);
            l[..end].trim().rsplit([' ', '*']).next().unwrap()
        })
        .collect();
    assert_eq!(
        declared,
        [
            "vmmate_vkrec_on",
            "vmmate_vkrec_configure",
            "vmmate_vkrec_call",
            "vmmate_vkrec_replay"
        ]
    );
    assert!(PE.contains("pub static vmmate_vkrec_on: AtomicI32"));
    for f in &declared[1..3] {
        assert!(
            PE.contains(&format!("pub unsafe extern \"C\" fn {f}(")),
            "{f}"
        );
    }
    assert!(UNIX.contains("pub unsafe extern \"C\" fn vmmate_vkrec_replay("));
}
