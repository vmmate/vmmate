//! Tiny PEs built with mingw-w64 at test time (skipped when the cross compiler is absent) for
//! exact cases: forwarders, NONAME ordinals, delay imports, TLS callbacks, DIR64/HIGHLOW
//! relocations, an import cycle, and the bootstrap shape (kernel32 -> kernelbase -> ntdll).

mod common;

use std::collections::BTreeMap;
use std::path::Path;

use common::{mingw, run, scratch};
use vmmate_pe::apiset::ApiSetMap;
use vmmate_pe::exports::{Export, Exports, ForwardSymbol};
use vmmate_pe::imports::{DelayImports, ImportRef, Imports};
use vmmate_pe::map::map_image;
use vmmate_pe::plan::{Config, Diagnostic, Dir, Limits, Planner, Step};
use vmmate_pe::reloc::{Reloc, Relocs, relocate};
use vmmate_pe::verify::{Violation, check};
use vmmate_pe::{Pe, tls};

const C_C: &str = "int c_func(void) { return 1; }\n\
int __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n";
const C_DEF: &str = "LIBRARY c.dll\nEXPORTS\nc_func\n";

const B_C: &str = "int b_func(void) { return 42; }\n\
int b_ord(void) { return 5; }\n\
static int local1(void) { return 1; }\n\
int (*b_table[])(void) = { local1, b_func, b_ord };\n\
int __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n";
const B_DEF: &str =
    "LIBRARY b.dll\nEXPORTS\nb_func\nb_ord @5 NONAME\nb_fwd = c.c_func\nb_table DATA\n";
const D_DEF: &str = "LIBRARY d.dll\nEXPORTS\nd_func\n";

const A_C: &str = r#"
typedef void (__stdcall *tls_cb)(void *, unsigned long, void *);
__declspec(dllimport) int b_func(void);
__declspec(dllimport) int b_fwd(void);
__declspec(dllimport) int b_ord(void);
int d_func(void);
static int local1(void) { return 1; }
static int local2(void) { return 2; }
int (*ltable[])(void) = { local1, local2 };
static void __stdcall cb1(void *h, unsigned long r, void *p) { (void)h; (void)r; (void)p; }
static void __stdcall cb2(void *h, unsigned long r, void *p) { (void)h; (void)r; (void)p; }
tls_cb tls_callbacks[] = { cb1, cb2, 0 };
unsigned long _tls_index;
char tls_start[16] = "tls template";
char tls_end;
typedef __SIZE_TYPE__ uptr;
const struct { uptr start, end, index, callbacks; unsigned long zero, chars; } _tls_used = {
  (uptr)tls_start, (uptr)&tls_end, (uptr)&_tls_index, (uptr)tls_callbacks, 32, 0 };
void *__stdcall __delayLoadHelper2(void *desc, void **slot) { (void)desc; return *slot; }
int start(void) { return b_func() + b_fwd() + b_ord() + d_func() + ltable[0](); }
"#;

fn write(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(name), text).unwrap();
}

struct Built {
    files: BTreeMap<String, Vec<u8>>,
    /// a.exe's Delay Import Directory (DataDirectory[13]) is filled. GNU ld fills it from
    /// binutils 2.45 on (dlltool's .didat sections, PR 32675); older ld (Ubuntu 24.04's 2.41) links
    /// dlltool's delay descriptor into .text and leaves the directory empty, so a loader never
    /// sees the delay import.
    delay_dir: bool,
}

/// Whether the toolchain's own objdump reports a non-empty Delay Import Directory in `exe`
/// (read without vmmate-pe, so a parser bug cannot pass as a toolchain gap). Panics when the
/// delay descriptor was not linked at all: then the recipe is broken, not the toolchain.
#[allow(
    clippy::disallowed_methods,
    reason = "the test toolchain, not an engine process"
)]
fn delay_dir_filled(arch: &str, dir: &Path, exe: &str) -> bool {
    let o = std::process::Command::new(format!("{arch}-w64-mingw32-objdump"))
        .args(["-p", "-t", exe])
        .current_dir(dir)
        .output()
        .expect("spawn objdump");
    assert!(o.status.success(), "objdump -p -t {exe} failed");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("__DELAY_IMPORT_DESCRIPTOR_libd_a"),
        "{arch}: {exe} links no delay import descriptor for d.dll"
    );
    let line = out
        .lines()
        .find(|l| l.contains("Delay Import Directory"))
        .expect("objdump -p prints the data directory");
    let rva = line
        .split_whitespace()
        .nth(2)
        .expect("Entry d <rva> <size>");
    u64::from_str_radix(rva, 16).expect("hex rva") != 0
}

fn skip_delay(arch: &str) {
    eprintln!(
        "SKIP delay-import assertions ({arch}): this mingw ld leaves the PE Delay Import Directory \
         empty (GNU ld fills it from binutils 2.45 on); every other assertion ran"
    );
}

/// Build c.dll, b.dll (forwarder to c, NONAME ordinal 5), a.exe (imports b, delay-imports d,
/// two TLS callbacks, a pointer table) for `arch`. `None` when the compiler is missing.
fn build(arch: &str) -> Option<Built> {
    let cc = mingw(arch)?;
    let dt = format!("{arch}-w64-mingw32-dlltool");
    let d = scratch(&format!("set-{arch}"));
    write(&d, "c.c", C_C);
    write(&d, "c.def", C_DEF);
    write(&d, "b.c", B_C);
    write(&d, "b.def", B_DEF);
    write(&d, "d.def", D_DEF);
    write(&d, "a.c", A_C);
    // i386 decorates: DllMain@12 -> _DllMain@12, start -> _start (and _tls_used -> __tls_used,
    // the name ld looks for on i386).
    let (dll_entry, exe_entry) = if arch == "i686" {
        ("_DllMain@12", "_start")
    } else {
        ("DllMain", "start")
    };
    let dt_args = |def: &str, dll: &str, out: &str, delay: bool| {
        let a = [
            "--input-def",
            def,
            "--dllname",
            dll,
            if delay {
                "--output-delaylib"
            } else {
                "--output-lib"
            },
            out,
        ];
        run(&dt, &a, &d);
    };
    dt_args("c.def", "c.dll", "libc_imp.a", false);
    dt_args("b.def", "b.dll", "libb.a", false);
    dt_args("d.def", "d.dll", "libd.a", true);
    let ent = |e: &str| format!("-Wl,--entry,{e}");
    let e1 = ent(dll_entry);
    run(
        &cc,
        &[
            "-O1",
            "-shared",
            "-nostdlib",
            "-o",
            "c.dll",
            "c.c",
            "c.def",
            &e1,
        ],
        &d,
    );
    run(
        &cc,
        &[
            "-O1",
            "-shared",
            "-nostdlib",
            "-o",
            "b.dll",
            "b.c",
            "b.def",
            &e1,
            "-L.",
            "-lc_imp",
        ],
        &d,
    );
    let e2 = ent(exe_entry);
    run(
        &cc,
        &[
            "-O1",
            "-nostdlib",
            "-o",
            "a.exe",
            "a.c",
            &e2,
            "-L.",
            "-lb",
            "-ld",
            "-Wl,--dynamicbase",
        ],
        &d,
    );
    let delay_dir = delay_dir_filled(arch, &d, "a.exe");
    let mut files = BTreeMap::new();
    for n in ["a.exe", "b.dll", "c.dll"] {
        files.insert(n.to_string(), std::fs::read(d.join(n)).unwrap());
    }
    let _ = std::fs::remove_dir_all(&d);
    Some(Built { files, delay_dir })
}

#[test]
fn exports_forwarders_and_noname_ordinals() {
    for arch in ["x86_64", "i686"] {
        let Some(b) = build(arch) else {
            eprintln!("SKIP: no {arch} mingw");
            return;
        };
        let pe = Pe::parse(&b.files["b.dll"]).unwrap();
        let ex = Exports::new(&pe).unwrap().unwrap();
        assert_eq!(ex.name, b"b.dll");
        assert!(matches!(
            ex.by_name(b"b_func", None).unwrap(),
            Some(Export::Rva(_))
        ));
        assert_eq!(
            ex.by_name(b"b_fwd", None).unwrap(),
            Some(Export::Forward {
                dll: b"c",
                symbol: ForwardSymbol::Name(b"c_func")
            })
        );
        // NONAME: reachable by ordinal only
        assert!(matches!(ex.by_ordinal(5).unwrap(), Some(Export::Rva(_))));
        assert_eq!(ex.by_name(b"b_ord", None).unwrap(), None);
        assert_eq!(ex.by_ordinal(ex.base + ex.n_functions).unwrap(), None);
        assert_eq!(ex.by_ordinal(0).unwrap(), None);
        // a wrong hint still finds the name by binary search
        assert!(matches!(
            ex.by_name(b"b_func", Some(999)).unwrap(),
            Some(Export::Rva(_))
        ));
    }
}

#[test]
fn imports_delay_imports_and_tls_callbacks() {
    for arch in ["x86_64", "i686"] {
        let Some(b) = build(arch) else { return };
        let pe = Pe::parse(&b.files["a.exe"]).unwrap();
        let dlls: Vec<_> = Imports::new(&pe).collect::<Result<_, _>>().unwrap();
        assert_eq!(dlls.len(), 1, "{arch}");
        assert_eq!(dlls[0].dll, b"b.dll");
        let mut what: Vec<_> = dlls[0].thunks(&pe).map(|t| t.unwrap().what).collect();
        what.sort_by_key(|w| format!("{w:?}"));
        let names: Vec<String> = what
            .iter()
            .map(|w| match w {
                ImportRef::Name { name, .. } => String::from_utf8_lossy(name).into_owned(),
                ImportRef::Ordinal(o) => format!("#{o}"),
            })
            .collect();
        assert_eq!(names, ["b_func", "b_fwd", "#5"], "{arch}");
        if b.delay_dir {
            let delay: Vec<_> = DelayImports::new(&pe).collect::<Result<_, _>>().unwrap();
            assert_eq!(delay.len(), 1);
            assert_eq!(delay[0].dll, b"d.dll");
            assert!(delay[0].module_handle_rva.is_some());
            let dthunks: Vec<_> = delay[0].thunks(&pe).collect::<Result<_, _>>().unwrap();
            assert!(
                matches!(
                    dthunks[..],
                    [vmmate_pe::imports::Thunk {
                        what: ImportRef::Name {
                            name: b"d_func",
                            ..
                        },
                        ..
                    }]
                ),
                "{dthunks:?}"
            );
        } else {
            skip_delay(arch);
        }

        let t = tls::parse(&pe).unwrap().expect("TLS directory");
        assert_eq!(t.callbacks.len(), 2, "{arch}");
        assert_eq!(t.size_of_zero_fill, 32);
        assert_eq!(
            pe.bytes_at(t.raw_data.0, 12, "tls").unwrap(),
            b"tls template"
        );
        let text = pe
            .sections()
            .iter()
            .find(|s| s.name_str() == b".text")
            .unwrap();
        for cb in &t.callbacks {
            assert!(*cb >= text.virtual_address && *cb < text.virtual_address + text.mapped_size());
        }
    }
}

/// Relocations: x86_64 uses DIR64, i386 HIGHLOW; after relocation the pointer table and the
/// TLS directory's VAs moved by exactly the delta.
#[test]
fn relocations_move_pointer_tables() {
    for arch in ["x86_64", "i686"] {
        let Some(b) = build(arch) else { return };
        let pe = Pe::parse(&b.files["a.exe"]).unwrap();
        let relocs: Vec<_> = Relocs::new(&pe)
            .unwrap()
            .expect(".reloc")
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!relocs.is_empty());
        for r in &relocs {
            match (arch, r) {
                ("x86_64", Reloc::Dir64 { .. }) | ("i686", Reloc::HighLow { .. }) => {}
                _ => panic!("{arch}: unexpected {r:?}"),
            }
        }
        let tdir = pe.dir(vmmate_pe::image::dir::TLS).unwrap();
        let ps = pe.ptr_size();
        let mut img = map_image(&pe, 1 << 24).unwrap();
        let before = pe
            .ptr_at(tdir.rva + 3 * ps as u32, "tls callbacks va")
            .unwrap();
        let delta = 0x0100_0000u64;
        let n = relocate(&pe, &mut img, pe.image_base + delta).unwrap();
        assert_eq!(n, relocs.len());
        let mapped = Pe::parse_mapped(&img).unwrap();
        assert_eq!(
            mapped.ptr_at(tdir.rva + 3 * ps as u32, "tls").unwrap(),
            before + delta
        );
        // every relocated slot points into the image at the new base
        for r in &relocs {
            let v = mapped.ptr_at(r.rva(), "slot").unwrap();
            assert!(
                v >= pe.image_base + delta && v < pe.image_base + delta + pe.size_of_image as u64,
                "{arch}: {v:#x}"
            );
        }
    }
}

/// Process start with synthetic system DLLs: ntdll, kernelbase (imports ntdll), kernel32
/// (imports kernelbase + ntdll), and the app set. The plan maps the forwarder target c.dll even
/// though nothing imports it statically, binds after mapping, and passes every invariant.
#[test]
fn plan_with_forwarder_target_and_bootstrap() {
    let Some(cc) = mingw("x86_64") else { return };
    let Some(b) = build("x86_64") else { return };
    let d = scratch("sys");
    let dt = "x86_64-w64-mingw32-dlltool";
    write(
        &d,
        "nt.c",
        "int NtClose(void *h) { (void)h; return 0; }\nint __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n",
    );
    write(&d, "ntdll.def", "LIBRARY ntdll.dll\nEXPORTS\nNtClose\n");
    write(
        &d,
        "kb.c",
        "__declspec(dllimport) int NtClose(void *);\nint GetModuleHandleW(void *n) { return NtClose(n); }\nint __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n",
    );
    write(
        &d,
        "kernelbase.def",
        "LIBRARY kernelbase.dll\nEXPORTS\nGetModuleHandleW\n",
    );
    write(
        &d,
        "k32.c",
        "__declspec(dllimport) int GetModuleHandleW(void *);\n__declspec(dllimport) int NtClose(void *);\nint k32_GetModuleHandleW(void *n) { return GetModuleHandleW(n) + NtClose(n); }\nint __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n",
    );
    write(
        &d,
        "kernel32.def",
        "LIBRARY kernel32.dll\nEXPORTS\nGetModuleHandleW = k32_GetModuleHandleW\n",
    );
    for (def, lib) in [
        ("ntdll.def", "libntdll.a"),
        ("kernelbase.def", "libkernelbase.a"),
    ] {
        let dll = def.replace(".def", ".dll");
        run(
            dt,
            &["--input-def", def, "--dllname", &dll, "--output-lib", lib],
            &d,
        );
    }
    let sh = |out: &str, src: &str, def: &str, libs: &[&str]| {
        let mut a = vec![
            "-O1",
            "-shared",
            "-nostdlib",
            "-Wl,--entry,DllMain",
            "-o",
            out,
            src,
            def,
            "-L.",
        ];
        a.extend_from_slice(libs);
        run(&cc, &a, &d);
    };
    sh("ntdll.dll", "nt.c", "ntdll.def", &[]);
    sh("kernelbase.dll", "kb.c", "kernelbase.def", &["-lntdll"]);
    sh(
        "kernel32.dll",
        "k32.c",
        "kernel32.def",
        &["-lkernelbase", "-lntdll"],
    );
    let mut files = b.files.clone();
    for n in ["ntdll.dll", "kernelbase.dll", "kernel32.dll"] {
        files.insert(n.to_string(), std::fs::read(d.join(n)).unwrap());
    }
    let _ = std::fs::remove_dir_all(&d);

    let (mut app, mut sys) = (Dir::new("app"), Dir::new("system32"));
    for (n, bytes) in &files {
        if n.starts_with("kernel") || n.starts_with("ntdll") {
            sys.insert(n, bytes)
        } else {
            app.insert(n, bytes)
        }
    }
    let dirs = [app, sys];
    let apiset = ApiSetMap::default();
    let cfg = Config {
        dirs: &dirs,
        search: vec![0, 1],
        system: 1,
        known_dlls: vec![b"kernel32.dll"[..].into()],
        apiset: &apiset,
        limits: Limits::default(),
    };
    let mut p = Planner::new(&cfg);
    let exe = p
        .process_init("a.exe", &files["a.exe"], "ntdll.dll", &["kernel32.dll"])
        .unwrap();
    let id = |n: &str| p.module(n).unwrap();
    let (nt, k32, kb, bd, cd) = (
        id("ntdll.dll"),
        id("kernel32.dll"),
        id("kernelbase.dll"),
        id("b.dll"),
        id("c.dll"),
    );
    assert!(
        p.module("d.dll").is_none(),
        "delay imports are not loaded at start"
    );
    if b.delay_dir {
        assert_eq!(p.modules[exe as usize].delay, vec![&b"d.dll"[..]]);
    } else {
        skip_delay("x86_64");
    }
    assert_eq!(
        p.steps,
        vec![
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
            Step::Map(bd),
            Step::Map(cd), // forwarder target of b!b_fwd, found while binding a.exe
            Step::Bind(bd),
            Step::Bind(cd),
            Step::Bind(exe),
            Step::Publish(bd),
            Step::Publish(cd),
            Step::Init(bd),
            Step::Init(cd),
            Step::Init(exe),
            Step::RunEntry(exe),
        ]
    );
    assert_eq!(p.modules[exe as usize].deps, vec![bd, cd]);
    assert_eq!(p.modules[exe as usize].bound_symbols, 3);
    assert_eq!(p.modules[exe as usize].forwarded_symbols, 1);
    assert_eq!(p.modules[exe as usize].tls_slot, Some(0));
    assert_eq!(p.modules[exe as usize].tls_callbacks, 2);
    assert_eq!(p.verify(), vec![]);
    assert!(!p.failed && p.diags.is_empty(), "{:?}", p.diags);

    // Runtime LoadLibrary("d") (what the delay-load helper does): framed, own unit.
    let before = p.steps.len();
    let dl = p.load_library("d");
    assert_eq!(dl, None, "d.dll is not on the search path");
    assert_eq!(
        &p.steps[before..],
        &[Step::EnterLoadFrame, Step::LeaveLoadFrame]
    );
    assert!(
        p.diags
            .iter()
            .any(|d| matches!(d, Diagnostic::MissingDll { name, .. } if &**name == "d.dll"))
    );
    // LoadLibrary of an already loaded module adds no work.
    let before = p.steps.len();
    assert_eq!(p.load_library("C.DLL"), Some(cd));
    assert_eq!(
        &p.steps[before..],
        &[Step::EnterLoadFrame, Step::LeaveLoadFrame]
    );
    assert_eq!(p.verify(), vec![]);

    // The same graph in Wine's order (publish at map, kernel32 outside a frame) triggers PublishUnbound and MapOutsideFrameBeforeBootstrap.
    let wine = [
        Step::Premapped(exe),
        Step::Publish(exe),
        Step::Premapped(nt),
        Step::Bind(nt),
        Step::Publish(nt),
        Step::Map(k32),
        Step::Publish(k32),
        Step::Map(kb),
    ];
    let v = check(&p.graph(), Some(exe), &[k32], &wine);
    assert!(
        v.contains(&Violation::PublishUnbound { module: k32 }),
        "{v:?}"
    );
    assert!(
        v.contains(&Violation::MapOutsideFrameBeforeBootstrap { module: kb }),
        "{v:?}"
    );
}

/// e.dll and f.dll import each other: the init DFS reports the cycle, breaks it at the back
/// edge (f initialised before e, as Wine's process_attach does), and the plan stays valid.
#[test]
fn import_cycle_is_reported_and_broken() {
    let Some(cc) = mingw("x86_64") else { return };
    let dt = "x86_64-w64-mingw32-dlltool";
    let d = scratch("cycle");
    write(&d, "e.def", "LIBRARY e.dll\nEXPORTS\ne_func\n");
    write(&d, "f.def", "LIBRARY f.dll\nEXPORTS\nf_func\n");
    write(
        &d,
        "e.c",
        "__declspec(dllimport) int f_func(void);\nint e_func(void) { return f_func(); }\nint __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n",
    );
    write(
        &d,
        "f.c",
        "__declspec(dllimport) int e_func(void);\nint f_func(void) { return e_func(); }\nint __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n",
    );
    write(
        &d,
        "nt.c",
        "int NtClose(void *h) { (void)h; return 0; }\nint __stdcall DllMain(void *h, unsigned r, void *p) { (void)h; (void)r; (void)p; return 1; }\n",
    );
    write(&d, "ntdll.def", "LIBRARY ntdll.dll\nEXPORTS\nNtClose\n");
    write(
        &d,
        "app.c",
        "__declspec(dllimport) int e_func(void);\nint start(void) { return e_func(); }\n",
    );
    for (def, lib) in [("e.def", "libe.a"), ("f.def", "libf.a")] {
        run(
            dt,
            &[
                "--input-def",
                def,
                "--dllname",
                &def.replace(".def", ".dll"),
                "--output-lib",
                lib,
            ],
            &d,
        );
    }
    run(
        &cc,
        &[
            "-O1",
            "-shared",
            "-nostdlib",
            "-Wl,--entry,DllMain",
            "-o",
            "e.dll",
            "e.c",
            "e.def",
            "-L.",
            "-lf",
        ],
        &d,
    );
    run(
        &cc,
        &[
            "-O1",
            "-shared",
            "-nostdlib",
            "-Wl,--entry,DllMain",
            "-o",
            "f.dll",
            "f.c",
            "f.def",
            "-L.",
            "-le",
        ],
        &d,
    );
    run(
        &cc,
        &[
            "-O1",
            "-shared",
            "-nostdlib",
            "-Wl,--entry,DllMain",
            "-o",
            "ntdll.dll",
            "nt.c",
            "ntdll.def",
        ],
        &d,
    );
    run(
        &cc,
        &[
            "-O1",
            "-nostdlib",
            "-Wl,--entry,start",
            "-o",
            "app.exe",
            "app.c",
            "-L.",
            "-le",
        ],
        &d,
    );
    let files: BTreeMap<String, Vec<u8>> = ["e.dll", "f.dll", "ntdll.dll", "app.exe"]
        .iter()
        .map(|n| (n.to_string(), std::fs::read(d.join(n)).unwrap()))
        .collect();
    let _ = std::fs::remove_dir_all(&d);
    let mut dir = Dir::new("app");
    for (n, b) in &files {
        dir.insert(n, b);
    }
    let dirs = [dir];
    let apiset = ApiSetMap::default();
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
        .process_init("app.exe", &files["app.exe"], "ntdll.dll", &[])
        .unwrap();
    let (e, f) = (p.module("e.dll").unwrap(), p.module("f.dll").unwrap());
    assert!(
        p.diags
            .contains(&Diagnostic::ImportCycle { from: f, to: e }),
        "{:?}",
        p.diags
    );
    let inits = p.order(|s| {
        if let Step::Init(m) = s {
            Some(*m)
        } else {
            None
        }
    });
    let pos = |m| inits.iter().position(|&x| x == m).unwrap();
    assert!(pos(f) < pos(e) && pos(e) < pos(exe));
    assert_eq!(p.verify(), vec![]);
}

/// C++ decorated names longer than 256 bytes (Firefox's mozglue.dll exports such names) are
/// ordinary symbols: they bind by name and nothing is reported missing.
#[test]
fn long_symbol_names_bind() {
    let Some(cc) = mingw("x86_64") else {
        eprintln!("SKIP: no x86_64 mingw");
        return;
    };
    let d = scratch("longsym");
    let long = format!("f_{}", "x".repeat(600));
    write(
        &d,
        "l.c",
        &format!(
            "int {long}(void) {{ return 7; }}\nint __stdcall DllMain(void *h, unsigned r, void *p) {{ (void)h; (void)r; (void)p; return 1; }}\n"
        ),
    );
    write(&d, "l.def", &format!("LIBRARY l.dll\nEXPORTS\n{long}\n"));
    write(
        &d,
        "m.c",
        &format!(
            "__declspec(dllimport) int {long}(void);\nint start(void) {{ return {long}(); }}\n"
        ),
    );
    run(
        &cc,
        &[
            "-O1",
            "-shared",
            "-nostdlib",
            "-o",
            "l.dll",
            "l.c",
            "l.def",
            "-Wl,--entry,DllMain",
            "-Wl,--out-implib,libl.a",
        ],
        &d,
    );
    run(
        &cc,
        &[
            "-O1",
            "-nostdlib",
            "-o",
            "m.exe",
            "m.c",
            "-Wl,--entry,start",
            "-L.",
            "-ll",
        ],
        &d,
    );
    let (l, m) = (
        std::fs::read(d.join("l.dll")).unwrap(),
        std::fs::read(d.join("m.exe")).unwrap(),
    );
    let _ = std::fs::remove_dir_all(&d);
    let lpe = Pe::parse(&l).unwrap();
    let ex = Exports::new(&lpe).unwrap().unwrap();
    assert!(matches!(
        ex.by_name(long.as_bytes(), Some(0)).unwrap(),
        Some(Export::Rva(_))
    ));
    let mut app = Dir::new("app");
    app.insert("l.dll", &l);
    app.insert("ntdll.dll", &l);
    let dirs = [app];
    let apiset = ApiSetMap::default();
    let cfg = Config {
        dirs: &dirs,
        search: vec![0],
        system: 0,
        known_dlls: vec![],
        apiset: &apiset,
        limits: Limits::default(),
    };
    let mut p = Planner::new(&cfg);
    p.process_init("m.exe", &m, "ntdll.dll", &[]).unwrap();
    let id = p.module("m.exe").unwrap();
    let md = &p.modules[id as usize];
    assert_eq!(
        (md.bound_symbols, md.missing_symbols),
        (1, 0),
        "{:?}",
        p.diags
    );
    assert!(p.diags.is_empty(), "{:?}", p.diags);
}
