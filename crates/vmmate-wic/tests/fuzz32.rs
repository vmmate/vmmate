// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The crate's fuzz entry points (tests/fuzz_bodies, the same code cargo-fuzz runs) under the
//! wine-hosted mutation driver (tests/fuzz32/driver.rs at the repository root), for the i686
//! build under wine32, where libFuzzer has no runtime. Ignored: they run only when asked, with a
//! corpus, e.g.
//!   VMMATE_FUZZ32_CORPUS=Z:/workspace/fz/corpus VMMATE_FUZZ32_SECS=600 \
//!     cargo test -p vmmate-wic --test fuzz32 --target i686-pc-windows-gnu -- --ignored --exact --nocapture <name>

#[path = "../../../tests/fuzz32/driver.rs"]
mod driver;

mod bmp {
    include!("fuzz_bodies/bmp.rs");
}

mod convert {
    include!("fuzz_bodies/convert.rs");
}

mod deflate {
    include!("fuzz_bodies/deflate.rs");
}

mod enc {
    include!("fuzz_bodies/enc.rs");
}

mod gif {
    include!("fuzz_bodies/gif.rs");
}

mod heif {
    include!("fuzz_bodies/heif.rs");
}

mod ico {
    include!("fuzz_bodies/ico.rs");
}

mod inflate {
    include!("fuzz_bodies/inflate.rs");
}

mod jpeg {
    include!("fuzz_bodies/jpeg.rs");
}

mod jpegscan {
    include!("fuzz_bodies/jpegscan.rs");
}

mod meta_ifd {
    include!("fuzz_bodies/meta_ifd.rs");
}

mod meta_jpeg {
    include!("fuzz_bodies/meta_jpeg.rs");
}

mod meta_xmp {
    include!("fuzz_bodies/meta_xmp.rs");
}

mod png {
    include!("fuzz_bodies/png.rs");
}

mod tiff {
    include!("fuzz_bodies/tiff.rs");
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_bmp() {
    driver::run("bmp", 8192, bmp::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_convert() {
    driver::run("convert", 8192, convert::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_deflate() {
    driver::run("deflate", 65536, deflate::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_enc() {
    driver::run("enc", 4096, enc::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_gif() {
    driver::run("gif", 65536, gif::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_heif() {
    driver::run("heif", 65536, heif::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_ico() {
    driver::run("ico", 65536, ico::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_inflate() {
    driver::run("inflate", 65536, inflate::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_jpeg() {
    driver::run("jpeg", 65536, jpeg::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_jpegscan() {
    driver::run("jpegscan", 65536, jpegscan::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_meta_ifd() {
    driver::run("meta_ifd", 65536, meta_ifd::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_meta_jpeg() {
    driver::run("meta_jpeg", 65536, meta_jpeg::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_meta_xmp() {
    driver::run("meta_xmp", 65536, meta_xmp::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_png() {
    driver::run("png", 65536, png::run);
}

#[test]
#[ignore = "fuzz driver: needs VMMATE_FUZZ32_CORPUS"]
fn fuzz32_tiff() {
    driver::run("tiff", 65536, tiff::run);
}

/// The generated seeds reach the parsers instead of their header checks (6 of
/// 8 meta_ifd seeds pointed the IFD start before IFD0 and were Corrupt). Host only: it runs
/// fuzz/gen-seeds.py.
#[cfg(not(windows))]
#[test]
fn generated_seeds_parse() {
    use vmmate_wic::codec::{Error, tiff::Tiff};
    use vmmate_wic::meta::{self, Format};
    let out = std::env::temp_dir().join(format!("wic-gen-seeds-{}", std::process::id()));
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/fuzz/gen-seeds.py");
    let ok = std::process::Command::new("python3")
        .args(["-I", script])
        .arg(&out)
        .stdout(std::process::Stdio::null())
        .status()
        .expect("python3");
    assert!(ok.success());
    let files = |t: &str| {
        let mut v: Vec<_> = std::fs::read_dir(out.join(t))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        v.sort();
        assert!(!v.is_empty(), "{t}");
        v.into_iter()
            .map(|p| (p.display().to_string(), std::fs::read(p).unwrap()))
    };
    for (name, d) in files("meta_ifd") {
        let (&sel, rest) = d.split_first().unwrap();
        let format =
            [Format::Ifd, Format::Exif, Format::Gps, Format::App1][usize::from(sel >> 1) & 3];
        let r = meta::read_at(format, rest, usize::from(sel >> 3), sel & 1 == 0);
        assert!(r.is_ok(), "{name}: {:?}", r.err());
    }
    for (name, d) in files("meta_jpeg") {
        let blocks = meta::jpeg_blocks(&d);
        assert!(!blocks.is_empty(), "{name}");
        for (f, r) in blocks {
            assert!(meta::read_at_ex(f, &d[r], 0, true).is_ok(), "{name}: {f:?}");
        }
    }
    for (name, d) in files("meta_xmp") {
        assert!(meta::read(Format::Xmp, &d, true).is_ok(), "{name}");
    }
    for (name, d) in files("tiff") {
        let e = Tiff::new(&d).err();
        assert!(
            e.is_none() || e == Some(Error::Unsupported),
            "{name}: {e:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&out);
}
