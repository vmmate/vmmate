//! The fuzz bodies (tests/fuzz_bodies, the same code cargo-fuzz runs from fuzz/fuzz_targets)
//! on every seed of fuzz/seeds/<target>/ and every regression input of
//! tests/fuzz_regress/<target>/ (crashes the fuzzer found, kept after the fix). The seeds are
//! built by each body's `seeds()` with the crate's own encoders and must match the files, so
//! a protocol change that stales them fails here; each seed must drive its body (`run`
//! returns more than 0), so a seed directory that no longer reaches the code fails instead of
//! fuzzing nothing. Rewrite the files with VMMATE_SVCHOST_WRITE_SEEDS=1.

use std::path::Path;

macro_rules! bodies {
    ($($m:ident),*) => {
        $(
            #[allow(dead_code, reason = "each body uses part of the shared source")]
            mod $m {
                include!("fuzz_bodies/common.rs");
                include!(concat!("fuzz_bodies/", stringify!($m), ".rs"));
            }
        )*
        type Target = (&'static str, fn(&[u8]) -> usize, fn() -> Vec<Vec<u8>>);
        const TARGETS: &[Target] = &[$((stringify!($m), $m::run, $m::seeds)),*];
    };
}

bodies!(pdu, ndr, scm_svcctl, rpcss, devproto, boot);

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
fn seeds_are_current_and_drive_the_bodies() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
    let write = std::env::var_os("VMMATE_SVCHOST_WRITE_SEEDS").is_some();
    for (name, run, seeds) in TARGETS {
        let want: Vec<(String, Vec<u8>)> = seeds()
            .into_iter()
            .enumerate()
            .map(|(i, s)| (format!("seed-{i:02}"), s))
            .collect();
        let dir = root.join(name);
        if write {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for (f, s) in &want {
                std::fs::write(dir.join(f), s).unwrap();
            }
        }
        let have = inputs(&dir);
        assert!(!have.is_empty(), "{name}: no seeds in fuzz/seeds/{name}");
        assert!(
            have == want,
            "{name}: fuzz/seeds/{name} differs from seeds() (VMMATE_SVCHOST_WRITE_SEEDS=1 rewrites it)"
        );
        for (file, data) in &have {
            assert!(run(data) > 0, "{name}: seed {file} drives nothing");
        }
        eprintln!("{name}: seeds={}", have.len());
    }
}

#[test]
fn regressions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fuzz_regress");
    for (name, run, _) in TARGETS {
        for (_, data) in inputs(&root.join(name)) {
            run(&data);
        }
    }
}
