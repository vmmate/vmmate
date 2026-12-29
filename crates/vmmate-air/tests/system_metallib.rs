//! Compatibility test: our parser must accept the metallibs of the system frameworks (read-only)
//! when they exist, in particular metadata groups whose size counts its own 4-byte
//! field. Skips on hosts without macOS system libraries.

use vmmate_air::metallib;

#[test]
fn parses_apple_metallibs() {
    let dir =
        std::path::Path::new("/System/Library/Frameworks/CoreImage.framework/Versions/A/Resources");
    let Ok(entries) = std::fs::read_dir(dir) else {
        println!("SKIP: no {}", dir.display());
        return;
    };
    let mut checked = 0;
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "metallib") {
            continue;
        }
        let data = std::fs::read(&p).unwrap();
        if !data.starts_with(b"MTLB") {
            continue;
        }
        let lib = metallib::parse(&data).unwrap_or_else(|e| panic!("{}: {e:?}", p.display()));
        assert!(!lib.functions.is_empty(), "{}", p.display());
        for f in &lib.functions {
            assert!(!f.name.is_empty());
            if lib
                .functions
                .iter()
                .filter(|g| g.bitcode == f.bitcode)
                .count()
                == 1
            {
                assert_eq!(
                    f.hash_ok,
                    Some(true),
                    "{}: {}: own module, HASH must be its SHA-256",
                    p.display(),
                    f.name
                );
            }
        }
        checked += 1;
        if checked == 8 {
            break;
        }
    }
    println!("parsed {checked} system metallibs");
}
