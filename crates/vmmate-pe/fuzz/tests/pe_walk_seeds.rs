//! Every seed through the pe_walk body (the code the fuzz target runs), on stable:
//! `cargo test --manifest-path crates/vmmate-pe/fuzz/Cargo.toml`. The seeds must reach the walkers
//! they are there for, or the fuzzer starts from nothing.

include!("../../tests/fuzz_bodies/pe_walk.rs");

fn seeds() -> Vec<(String, Vec<u8>)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds/pe");
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&p).unwrap(),
            )
        })
        .collect();
    v.sort();
    assert_eq!(v.len(), 4, "seeds/pe: run seeds/gen-pe-seeds.sh");
    v
}

#[test]
fn seeds_reach_every_table() {
    for (name, b) in seeds() {
        assert!(b.len() < 64 << 10, "{name}: {} bytes", b.len());
        run(&b);
        let pe = Pe::parse(&b).unwrap();
        let apiset = schema();
        let dlls = walk(&pe, &apiset);
        assert!(
            dlls.iter().any(|d| d.eq_ignore_ascii_case(b"kernel32.dll")),
            "{name}"
        );
        assert!(Relocs::new(&pe).unwrap().is_some(), "{name}: relocs");
        assert!(tls::parse(&pe).unwrap().is_some(), "{name}: tls");
        let sys = system_dll(pe.is_64(), pe.machine);
        assert!(
            plan(&b, &dlls, &apiset, &sys),
            "{name}: the planner refused it"
        );
        let img = map_image(&pe, MAP_CAP).unwrap();
        assert!(Pe::parse_mapped(&img).is_ok(), "{name}: mapped view");
        if name.starts_with("app") {
            let d: Vec<_> = DelayImports::new(&pe).filter_map(Result::ok).collect();
            assert!(
                d.iter().any(|d| d.dll.eq_ignore_ascii_case(b"version.dll")),
                "{name}"
            );
            assert!(
                dlls.iter().any(|d| d.eq_ignore_ascii_case(b"seed.dll")),
                "{name}"
            );
        } else {
            let ex = Exports::new(&pe).unwrap().unwrap();
            assert!(matches!(
                ex.by_name(b"SeedTick", None).unwrap(),
                Some(Export::Forward { .. })
            ));
            assert!(matches!(ex.by_ordinal(40).unwrap(), Some(Export::Rva(_))));
            assert!(matches!(
                ex.by_name(b"seed_add", None).unwrap(),
                Some(Export::Rva(_))
            ));
        }
    }
}
