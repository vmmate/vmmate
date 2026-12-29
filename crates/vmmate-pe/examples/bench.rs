//! Benchmark: parse + plan the ~100-DLL closure of a typical app from Wine's builtin DLLs.
//!
//! cargo run --release -p vmmate-pe --example bench [-- <x86_64-windows dir> [iterations]]
//!
//! Reports median wall time per iteration and heap allocations (count, bytes) per iteration,
//! counted by a wrapper around the system allocator. The `unsafe` here is only that wrapper
//! (`GlobalAlloc` is an unsafe trait); the library itself is `#![forbid(unsafe_code)]`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use vmmate_pe::Pe;
use vmmate_pe::apiset::{ApiSet, ApiSetMap};
use vmmate_pe::exports::{Export, Exports};
use vmmate_pe::imports::Imports;
use vmmate_pe::plan::{Config, Dir, Limits, Planner};
use vmmate_pe::reloc::Relocs;

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

// SAFETY: forwards every call unchanged to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size() as u64, Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(n as u64, Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

/// A typical GUI app: the exe plus the DLLs apps commonly LoadLibrary at start.
const APP: &str = "iexplore.exe";
const EXTRA: &[&str] = &[
    "d3d11.dll",
    "dxgi.dll",
    "d3d9.dll",
    "opengl32.dll",
    "gdiplus.dll",
    "windowscodecs.dll",
    "dwrite.dll",
    "d2d1.dll",
    "ole32.dll",
    "oleaut32.dll",
    "uxtheme.dll",
    "dwmapi.dll",
    "winhttp.dll",
    "wininet.dll",
    "ws2_32.dll",
    "crypt32.dll",
    "bcrypt.dll",
    "secur32.dll",
    "dbghelp.dll",
    "msi.dll",
    "setupapi.dll",
    "winmm.dll",
    "dsound.dll",
    "mmdevapi.dll",
    "xinput1_4.dll",
    "dinput8.dll",
    "imm32.dll",
    "propsys.dll",
    "mfplat.dll",
    "msvcp140.dll",
    "vcruntime140.dll",
    "mshtml.dll",
    "jscript.dll",
    "urlmon.dll",
    "msxml3.dll",
    "d3dcompiler_47.dll",
    "xaudio2_9.dll",
    "wintrust.dll",
    "netapi32.dll",
    "iphlpapi.dll",
    "dnsapi.dll",
    "winspool.drv",
    "oleacc.dll",
    "msctf.dll",
    "hid.dll",
    "usp10.dll",
    "riched20.dll",
    "mscms.dll",
    "wldap32.dll",
    "userenv.dll",
    "version.dll",
    "cfgmgr32.dll",
    "powrprof.dll",
    "d3d12.dll",
    "mf.dll",
    "mfreadwrite.dll",
    "msvcp_win.dll",
    "concrt140.dll",
    "nsi.dll",
    "msimg32.dll",
];

fn closure(dir: &std::path::Path, roots: &[&str], apiset: &ApiSetMap) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut q: VecDeque<String> = roots.iter().map(|s| s.to_string()).collect();
    while let Some(name) = q.pop_front() {
        if out.contains_key(&name) {
            continue;
        }
        let Ok(bytes) = std::fs::read(dir.join(&name)) else {
            continue;
        };
        if let Ok(pe) = Pe::parse(&bytes) {
            let mut push = |raw: &[u8]| {
                let mut n = String::from_utf8_lossy(raw).to_ascii_lowercase();
                if !n.contains('.') {
                    n.push_str(".dll");
                }
                if let ApiSet::Target(t) = apiset.resolve(n.as_bytes(), name.as_bytes()) {
                    n = String::from_utf8_lossy(t).into_owned();
                }
                q.push_back(n);
            };
            for d in Imports::new(&pe).flatten() {
                push(d.dll);
            }
            if let Ok(Some(ex)) = Exports::new(&pe) {
                for (_, e) in ex.iter_named().flatten() {
                    if let Some(Export::Forward { dll, .. }) = e {
                        push(dll);
                    }
                }
            }
        }
        out.insert(name, bytes);
    }
    out
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn measure(iters: usize, mut f: impl FnMut() -> usize) -> (f64, u64, u64, usize) {
    let mut times = Vec::with_capacity(iters);
    let mut sink = 0;
    let (a0, b0) = (ALLOCS.load(Relaxed), BYTES.load(Relaxed));
    for _ in 0..iters {
        let t = Instant::now();
        sink += f();
        times.push(t.elapsed().as_secs_f64() * 1e6);
    }
    let (a, b) = (ALLOCS.load(Relaxed) - a0, BYTES.load(Relaxed) - b0);
    // the times vector was preallocated; per-iteration counts:
    (median(times), a / iters as u64, b / iters as u64, sink)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = args.get(1).map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join(".vmmate/engines/wine-cx26.3-vmm4/Wine.app/Contents/Resources/wine/lib/wine/x86_64-windows")
    });
    let iters: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(200);
    let schema = dir.join(vmmate_pe::apiset::SCHEMA_DLL);
    let apiset = std::fs::read(&schema)
        .map_err(|e| e.to_string())
        .and_then(|b| ApiSetMap::from_schema_dll(&b).map_err(|e| e.to_string()))
        .unwrap_or_else(|e| {
            eprintln!("no API-set schema at {}: {e}", schema.display());
            std::process::exit(2);
        });
    let mut roots = vec![APP, "ntdll.dll", "kernel32.dll"];
    roots.extend_from_slice(EXTRA);
    let files = closure(&dir, &roots, &apiset);
    if files.is_empty() {
        eprintln!("no images under {}", dir.display());
        std::process::exit(2);
    }
    let total: usize = files.values().map(|b| b.len()).sum();
    println!(
        "{} images, {:.1} MiB (closure of {APP} + {} common DLLs)",
        files.len(),
        total as f64 / (1 << 20) as f64,
        EXTRA.len()
    );

    let (t, a, b, _) = measure(iters, || {
        files.values().filter(|b| Pe::parse(b).is_ok()).count()
    });
    println!("parse headers+sections of all : {t:9.1} us  {a:6} allocs {b:9} bytes");

    let (t, a, b, _) = measure(iters, || {
        let mut n = 0;
        for bytes in files.values() {
            let Ok(pe) = Pe::parse(bytes) else { continue };
            for d in Imports::new(&pe).flatten() {
                n += d.thunks(&pe).count();
            }
            if let Ok(Some(ex)) = Exports::new(&pe) {
                n += ex.iter_named().count();
            }
            if let Ok(Some(r)) = Relocs::new(&pe) {
                n += r.count();
            }
            let _ = vmmate_pe::tls::parse(&pe);
            let _ = vmmate_pe::loadcfg::parse(&pe);
        }
        n
    });
    println!("walk every table of all       : {t:9.1} us  {a:6} allocs {b:9} bytes");

    let mut d = Dir::new("system32");
    for (n, bytes) in &files {
        d.insert(n, bytes);
    }
    let dirs = [d];
    let cfg = Config {
        dirs: &dirs,
        search: vec![0],
        system: 0,
        known_dlls: vec![],
        apiset: &apiset,
        limits: Limits::default(),
    };
    let mut summary = String::new();
    let (t, a, b, _) = measure(iters, || {
        let mut p = Planner::new(&cfg);
        p.process_init(APP, &files[APP], "ntdll.dll", &["kernel32.dll"])
            .expect("plan");
        for e in EXTRA {
            p.load_library(e);
        }
        if summary.is_empty() {
            let syms: u32 = p.modules.iter().map(|m| m.bound_symbols).sum();
            let missing: u32 = p.modules.iter().map(|m| m.missing_symbols).sum();
            let v = p.verify();
            summary = format!(
                "plan: {} modules, {} steps, {syms} symbols bound, {missing} missing, {} diags, {} violations",
                p.modules.len(),
                p.steps.len(),
                p.diags.len(),
                v.len()
            );
        }
        p.modules.len()
    });
    println!(
        "plan (process init + {} loads): {t:9.1} us  {a:6} allocs {b:9} bytes",
        EXTRA.len()
    );
    println!("{summary}");
}
