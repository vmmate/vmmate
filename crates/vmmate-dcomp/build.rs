//! The exports this DLL does not implement are forwarders to Wine's dcomp, installed beside it
//! as dcomp_wine.dll (per-export fallback): a module definition file with one
//! `name=dcomp_wine.name` line per named export and one `@N NONAME` line forwarding to
//! `dcomp_wine.#N` per ordinal-only export, linked into the DLL. The table is src/exports.rs
//! (Wine's dcomp.spec less the two implemented here; test `exports_match_wine_spec`).

#[allow(dead_code, reason = "IMPLEMENTED is for lib.rs's test")]
mod exports {
    include!("src/exports.rs");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/exports.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("-windows-") {
        return;
    }
    let mut def = String::from("EXPORTS\n");
    for n in exports::FORWARDED {
        def.push_str(&format!("  {n}=dcomp_wine.{n}\n"));
    }
    for o in exports::FORWARDED_ORDINALS {
        def.push_str(&format!("  ord{o}=\"dcomp_wine.#{o}\" @{o} NONAME\n"));
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("forward.def");
    std::fs::write(&out, def).unwrap();
    println!("cargo:rustc-cdylib-link-arg={}", out.display());
}
