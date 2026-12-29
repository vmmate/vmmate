//! Every seed through the pe_resource body (the code the fuzz target runs), on stable. The seeds
//! must carry what the controller reads: ProductName, two icon groups, PNG and DIB images.
//! No test harness (Cargo.toml): with one, icon.rs's own unit tests would build here against the
//! util stand-in; they run in crates/vmmate.

include!("../../tests/fuzz_bodies/pe_resource.rs");

fn main() {
    seeds_carry_version_and_icons();
    println!("pe_resource seeds: ok");
}

fn seeds_carry_version_and_icons() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds/pe");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let b = std::fs::read(&p).unwrap();
        run(&b);
        let pe = Pe::parse(&b).unwrap();
        assert_eq!(
            version_string(&pe, "ProductName").as_deref(),
            Some("Seed Product")
        );
        assert_eq!(
            version_string(&pe, "FileVersion").as_deref(),
            Some("1.2.3.4")
        );
        let first = icon_ico(&pe).unwrap();
        let mut budget = icon::Budget::default();
        assert_eq!(
            icon::decode_ico_all_within(&first, &mut budget).len(),
            2,
            "{}",
            p.display()
        );
        let second = icon_ico_at(&pe, 1).unwrap();
        assert!(
            icon::decode_ico(&second).is_some(),
            "4 bpp DIB of {}",
            p.display()
        );
        assert_eq!(icon_ico_at(&pe, -7), Some(second));
        assert!(icon_ico_at(&pe, 2).is_none());
        n += 1;
    }
    assert_eq!(n, 4);
}
