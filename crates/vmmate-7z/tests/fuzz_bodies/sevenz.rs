// The sevenz fuzz entry point, shared by fuzz/fuzz_targets/sevenz.rs (libFuzzer) and
// fuzz/tests/sevenz_seeds.rs (every seed on stable), so both run the same code.
//
// Two passes over one input. With a1-fuzz-farm's small limits (one thread, 8 MiB dictionaries):
// SFX discovery and config, start and (encoded) headers, streams info, every coder pipeline
// (LZMA, LZMA2, BCJ, BCJ2, Delta, ARM64) and the CRCs through Archive::test; a bomb ends as an
// error. With the limits the controller passes (runtime.rs install: Limits::default() but for
// max_total_size, which is ARTIFACT_CAP, 2 GiB there and 1 MiB here so an exec stays cheap; worker
// threads as the controller runs them): Archive::extract into an empty scratch directory, then
// containment: every entry name that path::sanitize accepts is a relative path of plain
// components, and everything on disk afterwards is a regular file or directory that an accepted
// entry names (no link, nothing outside). Also sfx::parse_config, path::sanitize and the raw LZMA
// prefix inno.rs reads, on the bytes themselves.
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use vmmate_7z::{Archive, Limits, path};

/// Largest unpacked total extracted per exec (the controller's cap is ARTIFACT_CAP, 2 GiB).
const EXTRACT_CAP: u64 = 1 << 20;

fn small() -> Limits {
    Limits {
        max_total_size: 16 << 20,
        max_files: 4096,
        max_dict_size: 8 << 20,
        max_name_len: 1024,
        max_header_size: 1 << 20,
        max_memory: 32 << 20,
        threads: 1,
    }
}

fn controller() -> Limits {
    Limits {
        max_total_size: EXTRACT_CAP,
        ..Limits::default()
    }
}

/// A per-process scratch directory (tmpfs when there is one).
fn scratch() -> PathBuf {
    let base = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    base.join(format!("vmmate-7z-fuzz-{}", std::process::id()))
}

/// What sanitize accepts can only name a path below the destination.
fn check_sanitized(name: &str, comps: &[String]) {
    assert!(!comps.is_empty() && comps.len() <= 64, "{name:?}: {comps:?}");
    for c in comps {
        assert!(!c.is_empty() && c != "." && c != "..", "{name:?}: {c:?}");
        assert!(!c.contains(['/', '\\', ':', '\0']), "{name:?}: {c:?}");
        assert!(c.chars().all(|ch| ch as u32 >= 0x20 && ch != '\u{7f}'), "{name:?}: {c:?}");
    }
    let p: PathBuf = comps.iter().collect();
    assert!(p.is_relative(), "{name:?}");
    assert!(
        p.components().all(|c| matches!(c, Component::Normal(_))),
        "{name:?} -> {}",
        p.display()
    );
}

/// Everything under `dir` is a directory or a regular file that `allowed` names.
fn walk(root: &Path, dir: &Path, allowed: &HashSet<PathBuf>, depth: usize) {
    assert!(depth <= 64);
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let rel = p.strip_prefix(root).unwrap().to_path_buf();
        let m = std::fs::symlink_metadata(&p).unwrap();
        assert!(m.is_dir() || m.is_file(), "{} is neither a file nor a directory", rel.display());
        assert!(allowed.contains(&rel), "{} is not an entry of the archive", rel.display());
        if m.is_dir() {
            walk(root, &p, allowed, depth + 1);
        }
    }
}

fn extract_contained(a: &Archive, lim: &Limits) {
    let mut allowed = HashSet::new();
    for e in a.entries() {
        let Ok(comps) = path::sanitize(&e.name, lim.max_name_len) else {
            return;
        };
        check_sanitized(&e.name, &comps);
        for i in 1..=comps.len() {
            allowed.insert(comps[..i].iter().collect::<PathBuf>());
        }
    }
    if a.entries().iter().map(|e| e.size).sum::<u64>() > EXTRACT_CAP {
        return;
    }
    let s = scratch();
    let _ = std::fs::remove_dir_all(&s);
    let dest = s.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    if let Ok(rep) = a.extract(&dest) {
        assert!(rep.bytes <= EXTRACT_CAP);
    }
    walk(&dest, &dest, &allowed, 0);
    std::fs::remove_dir_all(&s).unwrap();
}

pub fn run(data: &[u8]) {
    if let Ok(a) = Archive::from_source(Arc::new(data.to_vec()), small()) {
        let _ = (a.entries().len(), a.folders().len(), a.folder_methods(), a.sfx_config());
        let _ = a.archive_offset();
        let _ = a.test();
    }
    let lim = controller();
    if let Ok(a) = Archive::from_source(Arc::new(data.to_vec()), lim.clone()) {
        extract_contained(&a, &lim);
    }
    let _ = vmmate_7z::sfx::parse_config(data);
    let name = String::from_utf8_lossy(&data[..data.len().min(300)]);
    if let Ok(comps) = path::sanitize(&name, 256) {
        check_sanitized(&name, &comps);
    }
    if data.len() > 5 {
        let _ = vmmate_7z::lzma_raw_prefix(&data[5..], &data[..5], 1 << 16);
    }
}
