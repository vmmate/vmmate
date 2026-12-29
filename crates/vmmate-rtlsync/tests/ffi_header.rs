// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! glue/vmmate_rtlsync.h agrees with src/capi.rs: the same exported functions, the same `OsTable` fields in
//! the same order, the same flag values and the same counter count.

use std::collections::BTreeSet;

const HEADER: &str = include_str!("../glue/vmmate_rtlsync.h");
const CAPI: &str = include_str!("../src/capi.rs");

fn header_fns() -> BTreeSet<String> {
    HEADER
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| w.starts_with("vmmate_rtlsync_") && *w != "vmmate_rtlsync_os")
        .map(str::to_owned)
        .collect()
}

fn rust_fns() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for l in CAPI.lines().map(str::trim) {
        // the export! macro's `fn name(..)` lines and the hand-written `extern "C" fn name(..)` ones
        if !(l.starts_with("fn vmmate_rtlsync_") || l.contains("extern \"C\" fn vmmate_rtlsync_")) {
            continue;
        }
        let name = l.split("fn ").nth(1).unwrap().split('(').next().unwrap();
        out.insert(name.to_owned());
    }
    out
}

fn define(name: &str) -> u32 {
    let line = HEADER
        .lines()
        .find(|l| l.starts_with(&format!("#define {name} ")))
        .unwrap_or_else(|| panic!("no #define {name}"));
    line.split_whitespace().nth(2).unwrap().parse().unwrap()
}

#[test]
fn header_matches_exports() {
    let r = rust_fns();
    assert!(r.len() > 20, "{r:?}");
    assert_eq!(header_fns(), r, "header vs capi.rs exports");
}

#[test]
fn os_table_fields_in_order() {
    let body = HEADER
        .split("struct vmmate_rtlsync_os\n{")
        .nth(1)
        .unwrap()
        .split("};")
        .next()
        .unwrap();
    let c: Vec<String> = body
        .lines()
        .filter_map(|l| {
            let l = l.split("/*").next().unwrap().trim();
            if l.is_empty() {
                return None;
            }
            Some(match l.split("(*").nth(1) {
                Some(rest) => rest.split(')').next().unwrap().to_owned(),
                None => l
                    .trim_end_matches(';')
                    .split_whitespace()
                    .last()
                    .unwrap()
                    .to_owned(),
            })
        })
        .collect();
    let rust = CAPI
        .split("pub struct OsTable {")
        .nth(1)
        .unwrap()
        .split("\n}")
        .next()
        .unwrap();
    let r: Vec<String> = rust
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("pub "))
        .map(|l| {
            l.trim_start_matches("pub ")
                .split(':')
                .next()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(c, r);
}

#[test]
fn constants_agree() {
    use vmmate_rtlsync::{capi, os::Log, spin, stats};
    assert_eq!(define("VMMATE_RTLSYNC_FLAG_CS_SPIN"), capi::FLAG_CS_SPIN);
    assert_eq!(define("VMMATE_RTLSYNC_FLAG_WFE"), capi::FLAG_WFE);
    assert_eq!(define("VMMATE_RTLSYNC_FLAG_STATS"), capi::FLAG_STATS);
    assert_eq!(define("VMMATE_RTLSYNC_FLAG_SRW_SPIN"), capi::FLAG_SRW_SPIN);
    assert_eq!(
        define("VMMATE_RTLSYNC_DEFAULT_SPIN_NS"),
        spin::DEFAULT_SPIN_NS
    );
    assert_eq!(define("VMMATE_RTLSYNC_STATS_COUNT") as usize, stats::COUNT);
    for (name, v) in [
        ("VMMATE_RTLSYNC_LOG_CS_TIMEOUT", Log::CsTimeout),
        ("VMMATE_RTLSYNC_LOG_CS_NOT_ACQUIRED", Log::CsNotAcquired),
        ("VMMATE_RTLSYNC_LOG_SRW_NOT_EXCLUSIVE", Log::SrwNotExclusive),
        ("VMMATE_RTLSYNC_LOG_SRW_IS_EXCLUSIVE", Log::SrwIsExclusive),
        ("VMMATE_RTLSYNC_LOG_SRW_NOT_SHARED", Log::SrwNotShared),
        ("VMMATE_RTLSYNC_LOG_CS_SHUTDOWN", Log::CsShutdown),
    ] {
        assert_eq!(define(name), v as u32, "{name}");
    }
}
