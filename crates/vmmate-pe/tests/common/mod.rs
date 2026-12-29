//! Shared fixture helpers: Wine's builtin PE DLLs read in place (read-only; tests skip when the
//! engine is absent) and tiny PEs built with mingw-w64 into a scratch directory.
#![allow(
    dead_code,
    reason = "shared by several test binaries; each uses only some helpers"
)]

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

use vmmate_pe::Pe;
use vmmate_pe::apiset::{ApiSet, ApiSetMap};
use vmmate_pe::exports::{Export, Exports};
use vmmate_pe::imports::Imports;

/// `$VMMATE_WINE_PE_DIR` or the default engine's lib dir; `arch` = "x86_64" | "i386".
pub fn wine_dir(arch: &str) -> Option<PathBuf> {
    let base = match std::env::var_os("VMMATE_WINE_LIB") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME")?)
            .join(".vmmate/engines/wine-cx26.3-vmm4/Wine.app/Contents/Resources/wine/lib/wine"),
    };
    let d = base.join(format!("{arch}-windows"));
    d.join("kernel32.dll").is_file().then_some(d)
}

/// The engine's own API-set schema, read from `dir`'s schema DLL as the controller reads it at
/// run time (never compiled in). Panics when the engine directory lacks it: every engine ships it.
pub fn engine_schema(dir: &Path) -> ApiSetMap {
    let p = dir.join(vmmate_pe::apiset::SCHEMA_DLL);
    let b =
        std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e} (the engine ships it)", p.display()));
    ApiSetMap::from_schema_dll(&b).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

pub fn is_pe_name(n: &str) -> bool {
    let n = n.to_ascii_lowercase();
    [
        ".dll",
        ".exe",
        ".drv",
        ".sys",
        ".ocx",
        ".cpl",
        ".acm",
        ".ax",
        ".com",
        ".msstyles",
    ]
    .iter()
    .any(|e| n.ends_with(e))
}

/// Read the closure of `roots` (static imports + forwarder targets, API sets applied) from `dir`
/// into memory: only the files a load would touch, so tests stay small and fast.
pub fn read_closure(dir: &Path, roots: &[&str], apiset: &ApiSetMap) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut q: VecDeque<String> = roots.iter().map(|s| s.to_ascii_lowercase()).collect();
    while let Some(name) = q.pop_front() {
        if out.contains_key(&name) {
            continue;
        }
        let Ok(bytes) = std::fs::read(dir.join(&name)) else {
            continue;
        };
        let mut next = Vec::new();
        if let Ok(pe) = Pe::parse(&bytes) {
            let push = |raw: &[u8], next: &mut Vec<String>| {
                let mut n = String::from_utf8_lossy(raw).to_ascii_lowercase();
                if !n.contains('.') {
                    n.push_str(".dll");
                }
                if let ApiSet::Target(t) = apiset.resolve(n.as_bytes(), name.as_bytes()) {
                    n = String::from_utf8_lossy(t).into_owned();
                }
                next.push(n);
            };
            for d in Imports::new(&pe).flatten() {
                push(d.dll, &mut next);
            }
            if let Ok(Some(ex)) = Exports::new(&pe) {
                for (_, e) in ex.iter_named().flatten() {
                    if let Some(Export::Forward { dll, .. }) = e {
                        push(dll, &mut next);
                    }
                }
            }
        }
        out.insert(name, bytes);
        q.extend(next);
    }
    out
}

/// Deterministic xorshift PRNG for the fuzz-style tests.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// A fresh scratch directory unique to this call (tests run in parallel).
pub fn scratch(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("vmmate-pe-{}-{n}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

#[allow(
    clippy::disallowed_methods,
    reason = "the test toolchain, not an engine process"
)]
pub fn mingw(arch: &str) -> Option<String> {
    let cc = format!("{arch}-w64-mingw32-gcc");
    Command::new(&cc)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| cc)
}

/// Run a tool; panics with its stderr on failure (test setup, not code under test).
#[allow(
    clippy::disallowed_methods,
    reason = "the test toolchain, not an engine process"
)]
pub fn run(cmd: &str, args: &[&str], cwd: &Path) {
    let o = Command::new(cmd)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn tool");
    assert!(
        o.status.success(),
        "{cmd} {args:?} failed:\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
}
