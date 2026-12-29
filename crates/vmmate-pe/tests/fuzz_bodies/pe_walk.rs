// The pe_walk fuzz entry point, shared by fuzz/fuzz_targets/pe_walk.rs (libFuzzer) and
// fuzz/tests/seeds.rs (every seed on stable), so both run the same code.
//
// Every walker the controller and the loader plan use, on one input: the file view, the ARM64X EC
// view and the mapped (relocated) view, then a planner over a directory where the input stands in
// for the exe, ntdll, kernel32 and each DLL it imports. Errors are fine; a panic, a hang or an
// allocation the caps do not bound is a find. Invariants: RVA translation stays inside the input,
// a mapped image is exactly SizeOfImage, a plan the planner accepts verifies.
use vmmate_pe::apiset::{ApiSet, ApiSetMap};
use vmmate_pe::exports::{Export, Exports, parse_forwarder};
use vmmate_pe::imports::{DelayImports, ImportRef, Imports};
use vmmate_pe::map::map_image;
use vmmate_pe::plan::{Config, Dir, Limits, Planner};
use vmmate_pe::reloc::{Relocs, relocate};
use vmmate_pe::{Pe, arm64x, loadcfg, tls};

/// A small synthetic API-set schema (our own entries: a set with a host, one with a per-importer
/// override, one with none), so the planner's API-set paths run without an engine.
fn schema() -> ApiSetMap {
    ApiSetMap::parse(
        "api-ms-win-core-synch-l1-2-0 = kernelbase.dll\n\
         api-ms-win-core-processthreads-l1-1-0 = kernelbase.dll kernelbase.dll:kernel32.dll\n\
         api-ms-win-test-nohost-l1-1-0 =\n",
    )
    .unwrap_or_default()
}

/// Largest image mapped (the loader's own cap is larger; this keeps an exec cheap).
const MAP_CAP: u32 = 4 << 20;

/// Walk every table of `pe`; returns the DLL names it imports (at most 8, for the planner).
fn walk<'a>(pe: &Pe<'a>, apiset: &ApiSetMap) -> Vec<&'a [u8]> {
    let data = pe.data();
    for s in pe.sections() {
        let (off, len) = pe.raw_extent(s);
        let _ = (s.name_str(), s.mapped_size(), off.checked_add(len));
    }
    for i in 0..16 {
        if let Some(d) = pe.dir(i)
            && let Ok(off) = pe.rva_to_off(d.rva, 0, "fuzz")
        {
            assert!(off <= data.len(), "dir {i}: offset {off} past {}", data.len());
            if let Ok(b) = pe.bytes_at(d.rva, (d.size as usize).min(64), "fuzz") {
                assert!(b.len() == (d.size as usize).min(64));
            }
        }
        let _ = arm64x::ec_dir(pe, i);
    }
    let _ = pe.va_to_rva(pe.image_base.wrapping_add(u64::from(pe.entry_point)));
    let mut dlls = Vec::new();
    for d in Imports::new(pe).take(64) {
        let Ok(d) = d else { break };
        if dlls.len() < 8 {
            dlls.push(d.dll);
        }
        let _ = apiset.resolve(d.dll, b"kernel32.dll");
        for t in d.thunks(pe).take(4096) {
            let Ok(t) = t else { break };
            if let ImportRef::Name { name, .. } = t.what {
                assert!(name.len() <= 4096);
            }
        }
    }
    for d in DelayImports::new(pe).take(64) {
        let Ok(d) = d else { break };
        let _ = apiset.resolve(d.dll, b"kernel32.dll");
        for t in d.thunks(pe).take(4096) {
            if t.is_err() {
                break;
            }
        }
    }
    if let Ok(Some(ex)) = Exports::new(pe) {
        let mut names = Vec::new();
        for e in ex.iter_named().take(4096) {
            let Ok((name, target)) = e else { break };
            if names.len() < 16 {
                names.push(name);
            }
            if let Some(Export::Forward { dll, .. }) = target {
                let _ = apiset.resolve(dll, b"kernel32.dll");
            }
        }
        for (i, name) in names.iter().enumerate() {
            let _ = ex.by_name(name, Some(i as u16));
            let _ = ex.by_name(name, None);
        }
        for i in 0..ex.n_functions.min(64) {
            let _ = ex.by_index(i);
            let _ = ex.by_ordinal(ex.base.wrapping_add(i));
        }
        let _ = ex.by_ordinal(0);
        let _ = ex.by_ordinal(u32::MAX);
        let _ = ex.by_index(u32::MAX);
        if ex.n_names > 0 {
            let _ = ex.name_at(ex.n_names - 1);
        }
        let _ = ex.name_at(u32::MAX);
    }
    if let Ok(Some(r)) = Relocs::new(pe) {
        for x in r.take(1 << 16) {
            let Ok(x) = x else { break };
            let _ = (x.rva(), x.width());
        }
    }
    let _ = tls::parse(pe).map(|t| t.map(|t| t.block_size()));
    let _ = loadcfg::parse(pe);
    let _ = loadcfg::is_arm64x(pe);
    let _ = arm64x::values(pe);
    dlls
}

pub fn run(data: &[u8]) {
    if let Some(s) = data.get(..data.len().min(300)) {
        let _ = parse_forwarder(s);
    }
    // the input as an API-set schema DLL and as a bare namespace (the controller reads the
    // engine's at run time)
    let _ = ApiSetMap::from_schema_dll(data);
    let _ = ApiSetMap::from_namespace(data);
    let Ok(pe) = Pe::parse(data) else { return };
    let apiset = schema();
    let dlls = walk(&pe, &apiset);
    if let Some(ec) = arm64x::ec_view(&pe) {
        walk(&ec, &apiset);
    }
    if let Ok(mut img) = map_image(&pe, MAP_CAP) {
        assert_eq!(img.len() as u64, u64::from(pe.size_of_image), "mapped size");
        let _ = relocate(&pe, &mut img, pe.image_base.wrapping_add(0x10_0000));
        if let Ok(m) = Pe::parse_mapped(&img) {
            walk(&m, &apiset);
        }
    }
    let sys = system_dll(pe.is_64(), pe.machine);
    plan(data, &dlls, &apiset, &sys);
}

/// A system DLL as the engine ships it, from the planner's point of view: a PE of the input's
/// machine with no imports and no exports (ntdll and kernel32 are never the stranger's bytes).
fn system_dll(kind64: bool, machine: u16) -> Vec<u8> {
    let w16 = |v: &mut [u8], o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
    let w32 = |v: &mut [u8], o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
    let opt_size = if kind64 { 112 + 16 * 8 } else { 96 + 16 * 8 };
    let mut v = vec![0u8; 0x400];
    v[..2].copy_from_slice(b"MZ");
    w32(&mut v, 0x3c, 0x40);
    v[0x40..0x44].copy_from_slice(b"PE\0\0");
    let fh = 0x44;
    w16(&mut v, fh, machine);
    w16(&mut v, fh + 2, 1);
    w16(&mut v, fh + 16, opt_size as u16);
    w16(&mut v, fh + 18, 0x2022);
    let o = fh + 20;
    w16(&mut v, o, if kind64 { 0x20b } else { 0x10b });
    if kind64 {
        v[o + 24..o + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
    } else {
        w32(&mut v, o + 28, 0x1000_0000);
    }
    w32(&mut v, o + 32, 0x1000);
    w32(&mut v, o + 36, 0x200);
    w32(&mut v, o + 56, 0x2000);
    w32(&mut v, o + 60, 0x200);
    w32(&mut v, o + if kind64 { 108 } else { 92 }, 16);
    let st = o + opt_size;
    v[st..st + 5].copy_from_slice(b".data");
    w32(&mut v, st + 8, 0x200);
    w32(&mut v, st + 12, 0x1000);
    w32(&mut v, st + 16, 0x200);
    w32(&mut v, st + 20, 0x200);
    v
}

/// The planner as importcheck.rs runs it: the engine's ntdll and kernel32 (`sys`), and the input
/// as the exe and as every other DLL it imports (self-imports, cycles and forwarders into
/// itself), with small limits.
/// True when the planner accepted the input as an exe.
fn plan(data: &[u8], dlls: &[&[u8]], apiset: &ApiSetMap, sys: &[u8]) -> bool {
    let mut dir = Dir::new("system32");
    dir.insert("app.exe", data);
    let mut names = Vec::new();
    for d in dlls {
        let n = String::from_utf8_lossy(d).into_owned();
        if !n.is_empty() && n.len() <= 64 {
            dir.insert(&n, data);
            names.push(n);
        }
    }
    dir.insert("ntdll.dll", sys);
    dir.insert("kernel32.dll", sys);
    let dirs = [dir];
    let cfg = Config {
        dirs: &dirs,
        search: vec![0],
        system: 0,
        known_dlls: vec![b"kernel32.dll".to_vec().into()],
        apiset,
        limits: Limits {
            max_modules: 16,
            max_forward_depth: 4,
            max_symbol_diags: 4,
            max_thunks_per_module: 4096,
        },
    };
    let mut p = Planner::new(&cfg);
    if p.process_init("app.exe", data, "ntdll.dll", &["kernel32.dll"]).is_err() {
        return false;
    }
    let v = p.verify();
    assert!(v.is_empty(), "plan after process_init: {v:?}");
    for n in names.iter().take(2) {
        if !matches!(apiset.resolve(n.as_bytes(), b"app.exe"), ApiSet::Missing) {
            let _ = p.load_library(n);
        }
    }
    let _ = p.load_library("user32.dll");
    let v = p.verify();
    assert!(v.is_empty(), "plan after LoadLibrary: {v:?}");
    let _ = (p.graph(), p.names(&[0]));
    true
}
