//! vmmate-warm: built for x86_64-apple-darwin and run under Rosetta by `engine_warm` on the
//! Rosetta engines; on native arm64 engines an aarch64-apple-darwin build runs only `--gpu`.
//! Loads (`dlopen`, lazy, local) every `.so` and `.dylib` under the directory it is
//! given, so Rosetta translates each one now. Rosetta caches its translations per file
//! path: a newly installed or copied engine is cold, and its first app launch took
//! 8.3 s to the window instead of 1.75 s. Engine libraries that fail to
//! load on their own (unresolved symbols resolved by Wine at run time) are skipped; the
//! translation is requested when the file is mapped. Prints `<loaded> <failed>`.
//!
//! Usage: vmmate-warm <engine-wine-dir>
//!        vmmate-warm --gpu <libMoltenVK.dylib>
//!
//! `--gpu` prints what the engine's MoltenVK reports for the GPU win32u lists (vendor id,
//! device id, device UUID, device-local memory, name: the `VMMATE_GPU` line of the
//! controller's `gpuid.rs`), so `engine_warm` can check the controller's native computation
//! against it once per engine. Prints nothing when there is no instance or
//! not exactly one device.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn walk(dir: &Path, depth: u32, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() && depth < 8 {
            walk(&p, depth + 1, out);
        } else if ft.is_file()
            && matches!(p.extension().and_then(|x| x.to_str()), Some("so" | "dylib"))
        {
            out.push(p);
        }
    }
}

mod gpu;

fn main() {
    if std::env::args_os().nth(1).is_some_and(|a| a == "--gpu") {
        if let Some(lib) = std::env::args_os().nth(2)
            && let Some(line) = gpu::moltenvk_identity(Path::new(&lib))
        {
            println!("{line}");
        }
        // SAFETY: _exit has no preconditions (skips MoltenVK's destructors).
        unsafe { libc::_exit(0) };
    }
    let Some(root) = std::env::args_os().nth(1) else {
        eprintln!("usage: vmmate-warm <engine-wine-dir>");
        std::process::exit(2);
    };
    let mut libs = Vec::new();
    walk(Path::new(&root), 0, &mut libs);
    libs.sort();
    let (mut ok, mut failed) = (0, 0);
    for p in &libs {
        let Ok(c) = CString::new(p.as_os_str().as_bytes()) else {
            continue;
        };
        // SAFETY: c is a valid C string; the handle is intentionally never closed (the
        // process exits right after; closing could run library destructors early).
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if h.is_null() {
            failed += 1;
        } else {
            ok += 1;
        }
    }
    println!("{ok} {failed}");
    // Skip library destructors: exit without running them.
    // SAFETY: _exit has no preconditions.
    unsafe { libc::_exit(0) };
}
