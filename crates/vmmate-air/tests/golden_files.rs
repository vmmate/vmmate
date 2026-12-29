//! Golden files: the printed IR and the metallib bytes of every golden kernel are pinned in
//! tests/golden. A change to the writer that moves a byte shows up here first; regenerate with
//! VMMATE_AIR_BLESS=1 after checking the new output against LLVM (tests/llvm_crosscheck.rs).

use std::path::PathBuf;

use vmmate_air::air::AirTarget;
use vmmate_air::bitcode::BitcodeOptions;
use vmmate_air::{golden, metallib, text};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

#[test]
fn golden_files_match() {
    let bless = std::env::var_os("VMMATE_AIR_BLESS").is_some();
    let t = AirTarget::default();
    let mut mismatches = Vec::new();
    for k in [
        Some(golden::FILL),
        Some(golden::SAXPY),
        Some(golden::REDUCE),
        None,
    ] {
        let name = k.unwrap_or("air_golden_all");
        let m = golden::module(&t, k);
        let ll = text::print(&m).into_bytes();
        let lib = golden::library(&t, k, &BitcodeOptions::default()).unwrap();
        for (file, data) in [
            (format!("{name}.ll"), ll),
            (format!("{name}.metallib"), lib),
        ] {
            let path = dir().join(&file);
            if bless {
                std::fs::create_dir_all(dir()).unwrap();
                std::fs::write(&path, &data).unwrap();
                continue;
            }
            match std::fs::read(&path) {
                Ok(old) if old == data => {}
                _ => mismatches.push(file),
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "golden files differ (VMMATE_AIR_BLESS=1 to regenerate): {mismatches:?}"
    );
}

/// One module per function: in the all-in-one library each kernel has its own bitcode range and
/// its HASH is that module's SHA-256, never a hash shared with the other kernels.
#[test]
fn each_kernel_hashes_its_own_module() {
    let data = std::fs::read(dir().join("air_golden_all.metallib")).unwrap();
    let p = metallib::parse(&data).unwrap();
    let names: Vec<&str> = p.functions.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, [golden::FILL, golden::SAXPY, golden::REDUCE]);
    for (i, f) in p.functions.iter().enumerate() {
        assert_eq!(f.hash_ok, Some(true), "{}", f.name);
        let hash = metallib::sha256(&data[f.bitcode.clone()]);
        for g in &p.functions[i + 1..] {
            assert!(
                f.bitcode.end <= g.bitcode.start,
                "{} and {} share bitcode",
                f.name,
                g.name
            );
            assert_ne!(
                hash,
                metallib::sha256(&data[g.bitcode.clone()]),
                "{} and {}",
                f.name,
                g.name
            );
        }
        let single = std::fs::read(dir().join(format!("{}.metallib", f.name))).unwrap();
        let s = metallib::parse(&single).unwrap();
        assert_eq!(
            &single[s.functions[0].bitcode.clone()],
            &data[f.bitcode.clone()],
            "{}",
            f.name
        );
    }
}

#[test]
fn pinned_metallibs_parse() {
    for k in [
        golden::FILL,
        golden::SAXPY,
        golden::REDUCE,
        "air_golden_all",
    ] {
        let data = std::fs::read(dir().join(format!("{k}.metallib"))).unwrap();
        let p = metallib::parse(&data).unwrap();
        assert!(p.functions.iter().all(|f| f.hash_ok == Some(true)), "{k}");
        assert!(
            p.functions
                .iter()
                .all(|f| f.kind == metallib::FunctionType::Kernel),
            "{k}"
        );
    }
}
