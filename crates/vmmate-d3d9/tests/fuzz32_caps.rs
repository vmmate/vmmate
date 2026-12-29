//! VMMATE_D3D9_CAPS's fuzz entry point (tests/fuzz_bodies/d3d9_caps.rs, the code cargo-fuzz's
//! d3d9_caps target runs) under the wine-hosted mutation driver (tests/fuzz32/driver.rs at the
//! repository root), for the i686 build under wine32, and a fixed-seed smoke run on any target.
//!   VMMATE_FUZZ32_CORPUS=Z:/path/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-d3d9 --test fuzz32_caps --target i686-pc-windows-gnu -- --ignored --exact --nocapture fuzz32_d3d9_caps

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod d3d9_caps {
    include!("fuzz_bodies/d3d9_caps.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_d3d9_caps() {
    driver::run("d3d9_caps", 4096, d3d9_caps::run);
}

/// The body on a few hand-made inputs: packed elements with and without the caps, aligned
/// and not, a shader of the input's own, LockRect boxes in and past ATI levels.
#[test]
fn smoke() {
    let el = |offset: u16, ty: u8, usage: u8| -> [u8; 8] {
        let o = offset.to_le_bytes();
        [0, 0, o[0], o[1], ty, 0, usage, 0]
    };
    let end = [0xff, 0, 0, 0, 17, 0, 0, 0];
    for flags in 0..16u8 {
        for (w, h, bx) in [
            (8u16, 8u16, [0i16, 0, 0, 4, 4, 1]),
            (5, 6, [1, 1, 0, 5, 6, 1]),
            (5, 6, [-1, 0, 0, 9, 9, 1]),
            (65535, 65535, [0, 0, 0, 32767, 32767, 1]),
        ] {
            let mut d = vec![flags, 3, 0, 4, 0];
            d.extend(w.to_le_bytes());
            d.extend(h.to_le_bytes());
            for v in bx {
                d.extend(v.to_le_bytes());
            }
            for e in [
                el(0, 2, 0),
                el(12, 13, 3),
                el(16, 14, 5),
                el(22, 13, 1),
                end,
            ] {
                d.extend(e);
            }
            d.extend([0x00, 0x03, 0xfe, 0xff, 0xff, 0xff, 0, 0]);
            d3d9_caps::run(&d);
        }
    }
}
