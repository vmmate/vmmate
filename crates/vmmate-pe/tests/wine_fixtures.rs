//! Real-PE fixtures: Wine's builtin PE DLLs, read in place from the installed engine (skipped
//! when absent). Every table of every image must parse; the load plan for kernel32 + kernelbase
//! + ntdll must have the bind-before-publish shape; and Wine's own ordering must be flagged.

mod common;

use std::collections::BTreeMap;

use common::{engine_schema, is_pe_name, read_closure, wine_dir};
use vmmate_pe::exports::{Export, Exports};
use vmmate_pe::image::machine;
use vmmate_pe::imports::{DelayImports, ImportRef, Imports};
use vmmate_pe::map::map_image;
use vmmate_pe::plan::{Config, Dir, Limits, ModuleId, Planner, Step};
use vmmate_pe::reloc::{Reloc, Relocs, relocate};
use vmmate_pe::verify::{Violation, check};
use vmmate_pe::{Pe, loadcfg, tls};

#[derive(Default, Debug)]
struct Totals {
    files: usize,
    imports: usize,
    thunks: usize,
    delay: usize,
    exports: usize,
    forwarders: usize,
    relocs: usize,
    tls: usize,
    loadcfg: usize,
}

fn walk_all(pe: &Pe<'_>, t: &mut Totals) -> Result<(), vmmate_pe::Error> {
    for d in Imports::new(pe) {
        let d = d?;
        t.imports += 1;
        for th in d.thunks(pe) {
            th?;
            t.thunks += 1;
        }
    }
    for d in DelayImports::new(pe) {
        let d = d?;
        t.delay += 1;
        for th in d.thunks(pe) {
            th?;
        }
    }
    if let Some(ex) = Exports::new(pe)? {
        for e in ex.iter_named() {
            let (_, e) = e?;
            t.exports += 1;
            if matches!(e, Some(Export::Forward { .. })) {
                t.forwarders += 1;
            }
        }
        for i in 0..ex.n_functions {
            ex.by_index(i)?;
        }
    }
    if let Some(r) = Relocs::new(pe)? {
        for x in r {
            x?;
            t.relocs += 1;
        }
    }
    if tls::parse(pe)?.is_some() {
        t.tls += 1;
    }
    if loadcfg::parse(pe)?.is_some() {
        t.loadcfg += 1;
    }
    Ok(())
}

fn parse_every_file(arch: &str, want_machine: u16) {
    let Some(dir) = wine_dir(arch) else {
        eprintln!("SKIP: no Wine {arch}-windows dir");
        return;
    };
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| is_pe_name(n))
        .collect();
    names.sort();
    let mut t = Totals::default();
    let mut failures = Vec::new();
    for n in &names {
        let bytes = std::fs::read(dir.join(n)).unwrap();
        match Pe::parse(&bytes) {
            Ok(pe) => {
                assert_eq!(pe.machine, want_machine, "{n}");
                assert!(pe.wine_builtin, "{n} lacks Wine's builtin signature");
                if let Err(e) = walk_all(&pe, &mut t) {
                    failures.push(format!("{n}: {e}"));
                }
            }
            Err(e) => failures.push(format!("{n}: {e}")),
        }
        t.files += 1;
    }
    eprintln!("{arch}: {t:?}");
    assert!(t.files > 500, "only {} PE files", t.files);
    assert!(failures.is_empty(), "{failures:#?}");
    assert!(
        t.thunks > 10_000 && t.exports > 10_000 && t.relocs > 10_000,
        "{t:?}"
    );
}

#[test]
fn every_x86_64_builtin_parses_with_all_tables() {
    parse_every_file("x86_64", machine::AMD64);
}

#[test]
fn every_i386_builtin_parses_with_all_tables() {
    parse_every_file("i386", machine::I386);
}

/// The engine's own schema DLL, read as the controller reads it at run time: every arch's copy
/// parses, holds the whole schema (ref1: 672 entries each) and
/// resolves the core sets to kernelbase. Reads the engine's DLL in place; no copy of Wine's schema
/// is kept here. `$VMMATE_WINE_LIB` or the reference engine's lib dir; skipped without either.
#[test]
fn engine_api_set_schema_dlls_hold_the_whole_schema() {
    let lib = match std::env::var_os("VMMATE_WINE_LIB") {
        Some(p) => std::path::PathBuf::from(p),
        None => match std::env::var_os("HOME") {
            Some(h) => std::path::PathBuf::from(h).join(
                ".vmmate/engines/wine-arm64x-wow-ref1/Wine.app/Contents/Resources/wine/lib/wine",
            ),
            None => return,
        },
    };
    let mut lens = Vec::new();
    for arch in ["aarch64", "x86_64", "i386"] {
        let dir = lib.join(format!("{arch}-windows"));
        if !dir.join(vmmate_pe::apiset::SCHEMA_DLL).is_file() {
            continue;
        }
        let m = engine_schema(&dir);
        eprintln!("{arch}: {} api-set entries", m.len());
        assert!(m.len() > 600, "{arch}: only {} api-set entries", m.len());
        assert_eq!(
            m.resolve(b"api-ms-win-core-synch-l1-2-0.dll", b"app.exe"),
            vmmate_pe::apiset::ApiSet::Target(b"kernelbase.dll"),
            "{arch}"
        );
        lens.push(m.len());
    }
    if lens.is_empty() {
        eprintln!("SKIP: no engine schema DLL under {}", lib.display());
        return;
    }
    assert!(lens.windows(2).all(|w| w[0] == w[1]), "{lens:?}");
}

/// Relocating to a new base changes exactly the relocation sites, by exactly the delta, and
/// relocating back restores the original mapping.
#[test]
fn relocation_round_trip_on_real_dlls() {
    for (arch, dll) in [
        ("x86_64", "kernel32.dll"),
        ("x86_64", "user32.dll"),
        ("i386", "kernel32.dll"),
        ("i386", "user32.dll"),
    ] {
        let Some(dir) = wine_dir(arch) else { return };
        let bytes = std::fs::read(dir.join(dll)).unwrap();
        let pe = Pe::parse(&bytes).unwrap();
        let orig = map_image(&pe, 1 << 30).unwrap();
        let mut img = orig.clone();
        let new_base = pe.image_base + 0x1234_0000;
        let n = relocate(&pe, &mut img, new_base).unwrap();
        // x86_64 code is RIP-relative: few fixups; i386 code is full of absolute addresses.
        assert!(
            n > if arch == "i386" { 1000 } else { 5 },
            "{arch} {dll}: {n} fixups"
        );
        let mut sites = vec![false; img.len()];
        for r in Relocs::new(&pe).unwrap().unwrap() {
            let r = r.unwrap();
            sites[r.rva() as usize..r.rva() as usize + r.width()].fill(true);
            match r {
                Reloc::Dir64 { rva } => {
                    let at = rva as usize;
                    let a = u64::from_le_bytes(orig[at..at + 8].try_into().unwrap());
                    let b = u64::from_le_bytes(img[at..at + 8].try_into().unwrap());
                    assert_eq!(b, a.wrapping_add(0x1234_0000));
                }
                Reloc::HighLow { rva } => {
                    let at = rva as usize;
                    let a = u32::from_le_bytes(orig[at..at + 4].try_into().unwrap());
                    let b = u32::from_le_bytes(img[at..at + 4].try_into().unwrap());
                    assert_eq!(b, a.wrapping_add(0x1234_0000));
                }
                other => panic!("unexpected relocation type in {dll}: {other:?}"),
            }
        }
        for (i, (a, b)) in orig.iter().zip(&img).enumerate() {
            assert!(
                a == b || sites[i],
                "{dll}: byte {i:#x} changed outside a fixup"
            );
        }
        // relocate back: the mapped image describes itself, base = new_base
        let mut back = img.clone();
        let mut pe2 = Pe::parse(&bytes).unwrap();
        pe2.image_base = new_base;
        relocate(&pe2, &mut back, pe.image_base).unwrap();
        assert!(back == orig, "{dll}: round trip differs");
    }
}

/// The unbound-import static mechanism, reproduced from the bytes: kernel32's exported
/// GetModuleHandleW is `jmp [IAT slot]`, and until kernel32 is bound that slot holds the
/// hint/name RVA, not an address. Calling it before binding jumps to a small unmapped address.
#[test]
fn unbound_kernel32_thunk_jumps_to_its_hint_name_rva() {
    let Some(dir) = wine_dir("x86_64") else {
        return;
    };
    let bytes = std::fs::read(dir.join("kernel32.dll")).unwrap();
    let pe = Pe::parse(&bytes).unwrap();
    let ex = Exports::new(&pe).unwrap().unwrap();
    let Some(Export::Rva(stub)) = ex.by_name(b"GetModuleHandleW", None).unwrap() else {
        panic!("export")
    };
    // Wine's import thunks start with an 8-byte hot-patch nop (`lea 0x0(%rsp),%rsp`).
    let mut at = stub;
    if pe.bytes_at(at, 8, "stub").unwrap() == [0x48, 0x8d, 0xa4, 0x24, 0, 0, 0, 0] {
        at += 8;
    }
    let code = pe.bytes_at(at, 6, "stub").unwrap();
    assert_eq!(&code[..2], &[0xff, 0x25], "jmp qword ptr [rip+disp32]");
    let disp = i32::from_le_bytes(code[2..6].try_into().unwrap());
    let slot = (at as i64 + 6 + disp as i64) as u32;
    let mut found = false;
    for d in Imports::new(&pe) {
        let d = d.unwrap();
        for t in d.thunks(&pe) {
            let t = t.unwrap();
            if t.iat_rva == slot {
                assert_eq!(
                    t.what,
                    ImportRef::Name {
                        hint: t.what_hint(),
                        name: b"GetModuleHandleW"
                    }
                );
                let unbound = pe.u64_at(slot, "iat").unwrap();
                assert!(
                    unbound < pe.size_of_image as u64,
                    "unbound slot holds an RVA: {unbound:#x}"
                );
                let hint_name = (unbound & 0x7fff_ffff) as u32;
                assert_eq!(
                    pe.cstr_at(hint_name + 2, 64, "n").unwrap(),
                    b"GetModuleHandleW"
                );
                eprintln!(
                    "kernel32: GetModuleHandleW stub {stub:#x} -> IAT {slot:#x} = {unbound:#x} until bound"
                );
                found = true;
            }
        }
    }
    assert!(found, "IAT slot {slot:#x} not among kernel32's imports");
}

trait Hint {
    fn what_hint(&self) -> u16;
}
impl Hint for vmmate_pe::imports::Thunk<'_> {
    fn what_hint(&self) -> u16 {
        match self.what {
            ImportRef::Name { hint, .. } => hint,
            ImportRef::Ordinal(_) => 0,
        }
    }
}

fn plan_for<'a>(files: &'a BTreeMap<String, Vec<u8>>) -> Dir<'a> {
    let mut d = Dir::new("system32");
    for (n, b) in files {
        d.insert(n, b);
    }
    d
}

/// Process start for Wine's notepad.exe: the bootstrap unit is exactly
/// kernel32 -> kernelbase -> ntdll, inside a load frame, bound and published before anything
/// else is mapped, and the whole plan passes every invariant.
#[test]
fn plan_notepad_kernel32_kernelbase_ntdll() {
    for arch in ["x86_64", "i386"] {
        let Some(dir) = wine_dir(arch) else { return };
        let apiset = engine_schema(&dir);
        let files = read_closure(&dir, &["notepad.exe", "ntdll.dll", "kernel32.dll"], &apiset);
        let dirs = [plan_for(&files)];
        let cfg = Config {
            dirs: &dirs,
            search: vec![0],
            system: 0,
            known_dlls: vec![],
            apiset: &apiset,
            limits: Limits::default(),
        };
        let mut p = Planner::new(&cfg);
        let exe = p
            .process_init(
                "notepad.exe",
                &files["notepad.exe"],
                "ntdll.dll",
                &["kernel32.dll"],
            )
            .unwrap();
        let id = |n: &str| p.module(n).unwrap();
        let (nt, k32, kb) = (id("ntdll.dll"), id("kernel32.dll"), id("kernelbase.dll"));
        assert_eq!(
            &p.steps[..16],
            &[
                Step::Premapped(exe),
                Step::Publish(exe),
                Step::Premapped(nt),
                Step::Bind(nt),
                Step::Publish(nt),
                Step::EnterLoadFrame,
                Step::Map(k32),
                Step::Map(kb),
                Step::Bind(kb),
                Step::Bind(k32),
                Step::Publish(kb),
                Step::Publish(k32),
                Step::Init(nt),
                Step::Init(kb),
                Step::Init(k32),
                Step::LeaveLoadFrame,
            ],
            "{arch}: {:?}",
            p.names(&p.order(|s| if let Step::Map(m) = s { Some(*m) } else { None }))
        );
        assert_eq!(p.modules[k32 as usize].deps, vec![kb, nt]);
        assert_eq!(p.verify(), vec![], "{arch}");
        assert!(!p.failed, "{arch}: {:?}", p.diags);
        assert_eq!(p.steps.last(), Some(&Step::RunEntry(exe)));
        let maps = p.order(|s| if let Step::Map(m) = s { Some(*m) } else { None });
        let inits = p.order(|s| {
            if let Step::Init(m) = s {
                Some(*m)
            } else {
                None
            }
        });
        assert_eq!(inits.last(), Some(&exe));
        let bound: u32 = p.modules.iter().map(|m| m.bound_symbols).sum();
        let missing: u32 = p.modules.iter().map(|m| m.missing_symbols).sum();
        eprintln!(
            "{arch} notepad: {} modules, map {:?}\n  init {:?}\n  bound {bound} symbols, missing {missing}, diags {:?}",
            p.modules.len(),
            p.names(&maps),
            p.names(&inits),
            p.diags
        );
        assert!(bound > 500);
        // Every module is published only with its closure bound, at every point of the plan.
        assert_hook_safe(&p.graph(), &p.steps, k32);
    }
}

/// A Firefox-launcher-style NtMapViewOfSection hook (Firefox's launcher source is public in
/// mozilla-central, browser/app/winlauncher): on every mapping outside a load frame it calls into
/// kernel32 through an address computed in another process. That call
/// is safe only if kernel32 is bound (and so is everything it reaches). Also: whatever is
/// visible at any mapping is fully bound.
fn assert_hook_safe(deps: &[Vec<ModuleId>], steps: &[Step], k32: ModuleId) {
    let (mut bound, mut published) = (vec![false; deps.len()], vec![false; deps.len()]);
    let mut frame = 0;
    for s in steps {
        match *s {
            Step::EnterLoadFrame => frame += 1,
            Step::LeaveLoadFrame => frame -= 1,
            Step::Bind(m) => bound[m as usize] = true,
            Step::Publish(m) => published[m as usize] = true,
            Step::Map(m) => {
                if frame == 0 && m != k32 {
                    assert!(
                        bound[k32 as usize],
                        "hook calls kernel32 while unbound (at map of {m})"
                    );
                }
                for (v, p) in published.iter().enumerate() {
                    if *p && v != 0 {
                        assert!(bound[v], "module {v} visible but unbound at map of {m}");
                    }
                }
            }
            _ => {}
        }
    }
}

/// Wine's ntdll order (loader.c: alloc_module publishes in `build_module` before
/// `fixup_imports`; `loader_init` calls the internal `load_dll` for kernel32, no LdrLoadDll
/// frame) on the same real graph: the verifier reports the bind-before-publish and bootstrap
/// ordering defects.
#[test]
fn wine_order_on_real_graph_is_flagged() {
    let Some(dir) = wine_dir("x86_64") else {
        return;
    };
    let apiset = engine_schema(&dir);
    let files = read_closure(&dir, &["notepad.exe", "ntdll.dll", "kernel32.dll"], &apiset);
    let dirs = [plan_for(&files)];
    let cfg = Config {
        dirs: &dirs,
        search: vec![0],
        system: 0,
        known_dlls: vec![],
        apiset: &apiset,
        limits: Limits::default(),
    };
    let mut p = Planner::new(&cfg);
    let exe = p
        .process_init(
            "notepad.exe",
            &files["notepad.exe"],
            "ntdll.dll",
            &["kernel32.dll"],
        )
        .unwrap();
    let (nt, k32, kb) = (
        p.module("ntdll.dll").unwrap(),
        p.module("kernel32.dll").unwrap(),
        p.module("kernelbase.dll").unwrap(),
    );
    let wine = [
        Step::Premapped(exe),
        Step::Publish(exe),
        Step::Premapped(nt),
        Step::Bind(nt),
        Step::Publish(nt),
        Step::Map(k32),
        Step::Publish(k32), // alloc_module: visible now
        Step::Map(kb),      // fixup_imports(kernel32) -> load_dll(kernelbase): hook fires here
        Step::Publish(kb),
        Step::Bind(kb),
        Step::Bind(k32),
    ];
    let v = check(&p.graph(), Some(exe), &[k32], &wine);
    assert!(
        v.contains(&Violation::PublishUnbound { module: k32 }),
        "{v:?}"
    );
    // kernelbase is mapped (hook fires) while kernel32 is visible but unbound
    assert!(
        v.contains(&Violation::MapOutsideFrameBeforeBootstrap { module: kb }),
        "{v:?}"
    );
    assert!(
        v.contains(&Violation::MapOutsideFrameBeforeBootstrap { module: k32 }),
        "{v:?}"
    );
    // and our plan for the same inputs has none
    assert_eq!(p.verify(), vec![]);
}

/// An x86-64 program on the ARM64EC engine (arm64-wine.md §9): its imports resolve against
/// ARM64X system DLLs (machine ARM64 with CHPE metadata), which an x86-64 process loads through
/// their ARM64EC half. Wine's x86_64 notepad.exe planned against `wine-arm64x-dev`'s modules
/// must bind with no wrong-machine skip (skipped when either engine is absent).
#[test]
fn plan_x86_64_exe_on_arm64x_system_dlls() {
    let Some(x64) = wine_dir("x86_64") else {
        return;
    };
    let a64x = match std::env::var_os("VMMATE_WINE_LIB_ARM64X") {
        Some(p) => std::path::PathBuf::from(p),
        None => match std::env::var_os("HOME") {
            Some(h) => std::path::PathBuf::from(h)
                .join(".vmmate/engines/wine-arm64x-dev/Wine.app/Contents/Resources/wine/lib/wine"),
            None => return,
        },
    }
    .join("aarch64-windows");
    let Ok(k32) = std::fs::read(a64x.join("kernel32.dll")) else {
        return;
    };
    let k32pe = Pe::parse(&k32).unwrap();
    assert!(loadcfg::is_arm64x(&k32pe), "ARM64X kernel32");
    // The EC view (DVRT values) is AMD64 with its own export table: x86-64-only exports such as
    // __C_specific_handler are there and not in the native one.
    let ec = vmmate_pe::arm64x::ec_view(&k32pe).expect("EC view");
    assert_eq!(ec.machine, machine::AMD64);
    let has = |pe: &Pe<'_>| {
        Exports::new(pe).unwrap().is_some_and(|e| {
            e.by_name(b"__C_specific_handler", None)
                .ok()
                .flatten()
                .is_some()
        })
    };
    assert!(has(&ec) && !has(&k32pe), "EC-only export");
    let apiset = engine_schema(&a64x);
    let mut files = read_closure(
        &a64x,
        &["notepad.exe", "ntdll.dll", "kernel32.dll"],
        &apiset,
    );
    let exe = std::fs::read(x64.join("notepad.exe")).unwrap();
    assert_eq!(Pe::parse(&exe).unwrap().machine, machine::AMD64);
    // not a hybrid: x86-64 code, so only same-machine or ARM64X images pair with it
    assert!(!loadcfg::is_arm64x(&Pe::parse(&exe).unwrap()));
    files.insert("notepad.exe".into(), exe);
    let dirs = [plan_for(&files)];
    let cfg = Config {
        dirs: &dirs,
        search: vec![0],
        system: 0,
        known_dlls: vec![],
        apiset: &apiset,
        limits: Limits::default(),
    };
    let mut p = Planner::new(&cfg);
    p.process_init(
        "notepad.exe",
        &files["notepad.exe"],
        "ntdll.dll",
        &["kernel32.dll"],
    )
    .unwrap();
    assert!(!p.failed, "{:?}", p.diags);
    assert!(
        !p.diags
            .iter()
            .any(|d| matches!(d, vmmate_pe::plan::Diagnostic::WrongMachine { .. })),
        "{:?}",
        p.diags
    );
    let bound: u32 = p.modules.iter().map(|m| m.bound_symbols).sum();
    assert!(bound > 500, "bound {bound}");
}
