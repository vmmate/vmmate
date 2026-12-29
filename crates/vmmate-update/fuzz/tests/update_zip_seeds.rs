//! Every seed through the update_zip body (the code the fuzz target runs), on stable. Each seed
//! must be accepted whole. No test harness (Cargo.toml): src/zip.rs is compiled into this file.

include!("../../tests/fuzz_bodies/update_zip.rs");

fn main() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("seeds/update_zip");
    let mut n = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        let b = std::fs::read(&p).unwrap();
        let sum = extract(&b).unwrap_or_else(|| panic!("{} was refused", p.display()));
        assert!(sum.files >= 2 && sum.links >= 1, "{}: {sum:?}", p.display());
        if p.ends_with("app-appledouble") {
            assert_eq!(sum.skipped, 1);
        }
        n += 1;
    }
    assert_eq!(n, 3, "seeds/update_zip (run seeds/gen-update-seeds.py)");
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(sys::crc32_update(0, b"123456789"), 0xcbf4_3926);
        assert_eq!(
            sys::crc32_update(sys::crc32_update(0, b"1234"), b"56789"),
            0xcbf4_3926
        );
    }
    println!("update_zip seeds: {n} ok");
}
