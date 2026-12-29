// The pe_resource fuzz entry point, shared by fuzz/fuzz_targets/pe_resource.rs (libFuzzer) and
// fuzz/tests/seeds.rs (every seed on stable), so both run the same code.
//
// What the controller does with every installed program (crates/vmmate/src/apps.rs pe_info and
// pe_ico): the version strings it reads, the first icon group, the icon group a shell link names
// (every small index, negative ones are resource ids), then its own icon decoder on the `.ico`
// bytes it built (crates/vmmate/src/apps/icon.rs, included as is, as fuzz/../dock_icon.rs does).
// Errors are fine; a panic, a hang or an unbounded allocation is a find.
use vmmate_pe::Pe;
use vmmate_pe::resource::{icon_ico, icon_ico_at, version_string, version_value};

#[allow(
    dead_code,
    unused_imports,
    reason = "the decoder's other entry points serve the controller; its unit tests run there"
)]
#[path = "../../../vmmate/src/apps/icon.rs"]
mod icon;

/// What icon.rs's PNG encoder needs of the controller's util module (its output is not fuzzed:
/// it only ever encodes pixels the decoder produced).
#[allow(dead_code, reason = "only icon.rs's encoder calls these")]
mod util {
    pub fn png_chunk(_: &mut Vec<u8>, _: &[u8; 4], _: &[u8]) {}
    pub fn zlib(_: &[u8]) -> Result<Vec<u8>, ()> {
        Err(())
    }
}

/// The version keys the controller and its app list read.
const KEYS: [&str; 6] = [
    "ProductName",
    "FileDescription",
    "CompanyName",
    "ProductVersion",
    "FileVersion",
    "OriginalFilename",
];

/// An `.ico` the readers built: well-formed directory, then the decoder.
fn ico(b: &[u8]) {
    assert!(b.len() >= 6 && b[..4] == [0, 0, 1, 0], "icon_ico built a bad header");
    let n = u16::from_le_bytes([b[4], b[5]]) as usize;
    assert!(n > 0 && b.len() >= 6 + 16 * n, "icon_ico: {n} entries in {} bytes", b.len());
    let mut budget = icon::Budget::default();
    for (i, img) in icon::decode_ico_all_within(b, &mut budget).iter().enumerate() {
        assert!(img.w > 0 && img.h > 0 && img.px.len() == (img.w * img.h * 4) as usize);
        if i == 0 {
            let s = icon::scale(img, icon::OUT);
            assert_eq!(s.px.len(), (s.w * s.h * 4) as usize);
        }
    }
    let mut budget = icon::Budget::default();
    let _ = icon::decode_ico_within(b, &mut budget);
}

pub fn run(data: &[u8]) {
    let _ = version_value(data, "ProductName");
    let Ok(pe) = Pe::parse(data) else {
        let _ = icon::decode_dib(data);
        return;
    };
    for k in KEYS {
        if let Some(s) = version_string(&pe, k) {
            assert!(!s.is_empty() && s.trim() == s, "{k}: {s:?}");
        }
    }
    if let Some(b) = icon_ico(&pe) {
        ico(&b);
    }
    for i in -4..8 {
        if let Some(b) = icon_ico_at(&pe, i) {
            ico(&b);
        }
    }
    let _ = icon_ico_at(&pe, i32::MIN);
    let _ = icon_ico_at(&pe, i32::MAX);
}
