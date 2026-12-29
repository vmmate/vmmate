//! The real target: Git for Windows' PortableGit 7z SFX (LZMA lc=8 / 256 MiB dictionary,
//! Delta+LZMA, BCJ2 with three LZMA streams). Uses VMMate's download cache read-only;
//! skipped (with a note) when the file is not cached. Override with VMMATE_7Z_PORTABLEGIT.

mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;

use common::*;
use vmmate_7z::{Archive, Limits};

const SHA256: &str = "075e158ef8e1f0ab80b347e245405d3eca735c2dc88fd8e032e137d0ca61f61b";

fn cached() -> Option<PathBuf> {
    let p = match std::env::var_os("VMMATE_7Z_PORTABLEGIT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME")?)
            .join(".vmmate/cache/dl")
            .join(SHA256)
            .join("PortableGit-2.56.0.2-64-bit.7z.exe"),
    };
    p.is_file().then_some(p)
}

#[test]
fn portable_git_extracts_completely_with_all_crcs() {
    let Some(path) = cached() else {
        eprintln!("SKIP: PortableGit-2.56.0.2-64-bit.7z.exe not in ~/.vmmate/cache/dl");
        return;
    };
    let mut f = std::fs::File::open(&path).unwrap();
    assert_eq!(
        sha256(&mut f),
        SHA256,
        "cached download does not match its pinned hash"
    );

    let a = Archive::open(&path, Limits::default()).unwrap();
    assert_eq!(a.archive_offset(), 251_392);
    let cfg = a.sfx_config().expect("SFX config block");
    assert_eq!(
        cfg.get("RunProgram"),
        Some("git-bash.exe --needs-console --hide --no-cd --command=post-install.bat")
    );
    assert_eq!(cfg.get("InstallPath"), Some("%%S\\PortableGit"));
    let methods = a.folder_methods();
    assert!(
        methods
            .iter()
            .any(|m| m == "LZMA(030101)+LZMA(030101)+LZMA(030101)+BCJ2(0303011B)"),
        "{methods:?}"
    );
    assert!(
        methods.iter().any(|m| m == "LZMA(030101)+Delta(03)"),
        "{methods:?}"
    );

    let files: BTreeSet<String> = a
        .entries()
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.name.replace('\\', "/"))
        .collect();
    assert_eq!(files.len(), 9_611);

    let t = TempDir::new("portablegit");
    let rep = a.extract(t.path()).unwrap(); // verifies every CRC
    assert_eq!(rep.files, 9_611);
    assert!(rep.skipped.is_empty());
    let on_disk: BTreeSet<String> = tree(t.path())
        .into_iter()
        .filter(|p| !p.ends_with('/'))
        .collect();
    assert_eq!(
        on_disk, files,
        "extracted file set equals the archive's file set"
    );
    for p in [
        "cmd/git.exe",
        "usr/bin/bash.exe",
        "ucrt64/bin/git.exe",
        "git-bash.exe",
        "post-install.bat",
    ] {
        let bytes = std::fs::read(t.path().join(p)).unwrap();
        assert!(bytes.len() > 1000, "{p}");
    }
    assert_eq!(
        &std::fs::read(t.path().join("cmd/git.exe")).unwrap()[..2],
        b"MZ"
    );
}
