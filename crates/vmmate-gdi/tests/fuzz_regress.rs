// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
//! The fuzz bodies (tests/fuzz_bodies, the same code cargo-fuzz runs from fuzz/fuzz_targets) on
//! every seed of fuzz/seeds/<target>/ and every regression input of tests/fuzz_regress/<target>/
//! (crashes the fuzzer found, kept after the fix). Each seed must reach at least one primitive
//! call, so a seed directory that no longer drives the body fails here instead of fuzzing
//! nothing.

use std::path::Path;

macro_rules! bodies {
    ($($m:ident),*) => {
        $(
            #[allow(dead_code, reason = "each body uses part of the shared harness")]
            mod $m {
                include!("fuzz_bodies/common.rs");
                include!(concat!("fuzz_bodies/", stringify!($m), ".rs"));
            }
        )*
        const TARGETS: &[(&str, fn(&[u8]) -> usize)] = &[$((stringify!($m), $m::run)),*];
    };
}

bodies!(
    fill, blit, blend, glyph, convert, stretch, halftone, objtab, objstate
);

fn inputs(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<_> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

#[test]
fn seeds_reach_the_primitives() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (name, run) in TARGETS {
        let seeds = inputs(&root.join("fuzz/seeds").join(name));
        assert!(!seeds.is_empty(), "{name}: no seeds in fuzz/seeds/{name}");
        for (file, data) in &seeds {
            assert!(run(data) > 0, "{name}: seed {file} reaches no primitive");
        }
        eprintln!("{name}: {} seeds", seeds.len());
    }
}

#[test]
fn regressions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (name, run) in TARGETS {
        for (_, data) in inputs(&root.join("tests/fuzz_regress").join(name)) {
            run(&data);
        }
    }
}
