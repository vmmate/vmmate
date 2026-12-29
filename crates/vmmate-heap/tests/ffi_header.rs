// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! glue/vmmate_heap.h declares exactly the functions src/capi.rs exports.

use std::collections::BTreeSet;

fn header_fns() -> BTreeSet<String> {
    let h = include_str!("../glue/vmmate_heap.h");
    h.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| w.starts_with("vmmate_heap_") && *w != "vmmate_heap_os")
        .map(str::to_owned)
        .collect()
}

fn rust_fns() -> BTreeSet<String> {
    let src = include_str!("../src/capi.rs");
    let mut out = BTreeSet::new();
    let mut exported = false;
    for line in src.lines() {
        let l = line.trim();
        if l.starts_with("#[unsafe(no_mangle)]") {
            exported = true;
            continue;
        }
        if exported && l.contains("extern \"C\" fn ") {
            let name = l.split("fn ").nth(1).unwrap().split('(').next().unwrap();
            out.insert(name.trim().to_owned());
            exported = false;
        }
    }
    out
}

#[test]
fn header_matches_exports() {
    let h = header_fns();
    let r = rust_fns();
    assert!(!r.is_empty());
    assert_eq!(h, r, "header vs capi.rs exports");
}
