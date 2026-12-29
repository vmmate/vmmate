//! Wine's DIB engine as the test oracle.
//!
//! When the reference Wine source tree exists (`VMMATE_GDI_WINE_SRC`, default
//! `~/.vmmate/wine-ref/cx/sources/wine`; on Linux the pristine CrossOver 26.3 tree, see
//! scripts/linux-pregate.sh `gdi_oracle`) and the target is the macOS or Linux host, or
//! aarch64-unknown-linux-gnu from a Linux host (run under qemu-user), this compiles Wine's
//! `dlls/win32u/dibdrv/primitives.c` unchanged with the flags win32u.so is built with (`-O2`,
//! clang's default `-ffp-contract=on`, so HALFTONE's fused multiply-adds match; clang on Linux too, with
//! `-mfma` on x86_64 so the same contraction exists there), plus
//! `oracle/support.c`, into a static archive that only the integration tests link
//! (`rustc-link-arg-tests`), and sets `cfg(wine_oracle)`. The library itself never contains
//! Wine code from here. Without the tree the oracle tests compile to a skip.

use std::path::{Path, PathBuf};

fn extract(src: &str, start: &str, end_after: &str) -> Option<String> {
    let s = src.find(start)?;
    let anchor = s + src[s..].find(end_after)?;
    let close = anchor + src[anchor..].find("\n}\n")? + 3;
    Some(src[s..close].to_string())
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(wine_oracle)");
    println!("cargo::rerun-if-env-changed=VMMATE_GDI_WINE_SRC");
    println!("cargo::rerun-if-changed=oracle/support.c");
    let target = std::env::var("TARGET").unwrap_or_default();
    let host = std::env::var("HOST").unwrap_or_default();
    let linux_cross = host.contains("linux") && target == "aarch64-unknown-linux-gnu";
    if !(target == host && (target.contains("apple-darwin") || target.contains("linux"))
        || linux_cross)
    {
        return;
    }
    let src = std::env::var("VMMATE_GDI_WINE_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(&std::env::var("HOME").unwrap_or_default())
                .join(".vmmate/wine-ref/cx/sources/wine")
        });
    let w32 = src.join("dlls/win32u");
    let prim = w32.join("dibdrv/primitives.c");
    let (Ok(dib), Ok(objects)) = (
        std::fs::read_to_string(w32.join("dib.c")),
        std::fs::read_to_string(w32.join("dibdrv/objects.c")),
    ) else {
        return;
    };
    if !prim.exists() {
        return;
    }
    println!("cargo::rerun-if-changed={}", prim.display());
    println!("cargo::rerun-if-changed={}", w32.join("dib.c").display());
    println!(
        "cargo::rerun-if-changed={}",
        w32.join("dibdrv/objects.c").display()
    );
    let Some(table) = extract(
        &dib,
        "const RGBQUAD *get_default_color_table( int bpp )",
        "{",
    ) else {
        return;
    };
    let Some(rops) = extract(
        &objects,
        "#define ZERO",
        "void get_rop_codes(INT rop, struct rop_codes *codes)",
    ) else {
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(out.join("extracted.c"), format!("{table}\n{rops}\n"))
        .expect("write extracted.c");
    let mut build = cc::Build::new();
    if target.contains("linux") {
        build.compiler("clang");
    }
    #[cfg(target_arch = "x86_64")]
    if target.starts_with("x86_64") {
        if std::is_x86_feature_detected!("fma") {
            build.flag("-mfma");
        } else {
            println!(
                "cargo::warning=no FMA on this x86_64 build host: the oracle's Wine halftone is unfused and will diverge from the Rust (fused) lerp"
            );
        }
    }
    build
        .file(&prim)
        .file("oracle/support.c")
        .include(&w32)
        .include(src.join("include"))
        .include(&out)
        .define("__WINESRC__", None)
        .define("WINE_UNIX_LIB", None)
        .opt_level(2)
        .debug(false)
        .flag("-ffp-contract=on")
        .flag("-fno-strict-aliasing")
        .flag("-w")
        .cargo_metadata(false)
        .compile("vmmate_gdi_wine_oracle");
    let lib = out.join("libvmmate_gdi_wine_oracle.a");
    println!("cargo::rustc-link-arg-tests={}", lib.display());
    println!("cargo::rustc-cfg=wine_oracle");
}
