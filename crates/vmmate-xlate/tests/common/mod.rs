//! The DXIL corpora vmmate-dxil keeps (real game and sample shaders).

use std::path::PathBuf;

pub fn corpus() -> Vec<(String, Vec<u8>)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vmmate-dxil/tests/corpus");
    let mut v = Vec::new();
    for set in ["godot47", "dgs", "feature", "mesh"] {
        let mut names: Vec<_> = std::fs::read_dir(root.join(set))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "cso"))
            .collect();
        names.sort();
        for p in names {
            let name = format!("{set}/{}", p.file_name().unwrap().to_string_lossy());
            v.push((name, std::fs::read(&p).unwrap()));
        }
    }
    assert!(v.len() >= 100, "corpus: {} shaders", v.len());
    v
}

/// What a translation gives, comparable: the MSL, or the error.
pub fn translate(bytes: &[u8]) -> Result<String, String> {
    vmmate_dxil::translate(bytes, &vmmate_dxil::Options::default())
        .map(|t| t.source)
        .map_err(|e| e.to_string())
}
