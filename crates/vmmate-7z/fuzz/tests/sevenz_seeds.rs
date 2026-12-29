//! Every seed through the sevenz body (the code the fuzz target runs), on stable:
//! `cargo test --manifest-path crates/vmmate-7z/fuzz/Cargo.toml`. Each seed must open, test and
//! extract cleanly with both limit sets, or the fuzzer starts from nothing.

include!("../../tests/fuzz_bodies/sevenz.rs");

#[test]
fn seeds_open_test_and_extract() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds/sevenz");
    let mut methods = HashSet::new();
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let b = std::fs::read(&p).unwrap();
        run(&b);
        let a = Archive::from_source(Arc::new(b.clone()), small()).unwrap();
        let rep = a.test().unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert!(rep.files > 0, "{}", p.display());
        methods.extend(a.folder_methods());
        let lim = controller();
        let a = Archive::from_source(Arc::new(b), lim.clone()).unwrap();
        let s = scratch();
        let _ = std::fs::remove_dir_all(&s);
        std::fs::create_dir_all(&s).unwrap();
        let rep = a
            .extract(&s)
            .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        assert_eq!(rep.files, a.entries().iter().filter(|e| !e.is_dir).count());
        std::fs::remove_dir_all(&s).unwrap();
        n += 1;
    }
    assert_eq!(n, 9, "seeds/sevenz");
    let joined = methods.into_iter().collect::<Vec<_>>().join(" ");
    for m in ["LZMA", "LZMA2", "BCJ", "BCJ2", "Delta", "ARM64", "Copy"] {
        assert!(joined.contains(m), "no seed uses {m}: {joined}");
    }
}
