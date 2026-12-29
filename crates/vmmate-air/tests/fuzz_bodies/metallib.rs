// The metallib fuzz body, run by tests/metallib_fuzz.rs (every seed and a seeded mutation pass on
// stable, debug assertions on); written so a cargo-fuzz target can share it later.
//
// Contract: parse never panics, and whatever it accepts is internally consistent: every function's
// bitcode and public metadata ranges lie inside the data, its bitcode starts with a bitcode magic,
// and a library it accepts parses the same way again.

pub fn run(data: &[u8]) {
    let Ok(lib) = vmmate_air::metallib::parse(data) else {
        return;
    };
    for f in &lib.functions {
        assert!(f.bitcode.end <= data.len() && f.bitcode.start <= f.bitcode.end);
        assert!(f.public_md.end <= data.len() && f.public_md.start <= f.public_md.end);
        let body = &data[f.bitcode.clone()];
        assert!(
            body.starts_with(b"BC\xc0\xde") || body.starts_with(&0x0b17_c0de_u32.to_le_bytes())
        );
    }
    assert_eq!(vmmate_air::metallib::parse(data).ok(), Some(lib));
}
