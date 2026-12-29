//! Ground truth from mingw-w64 at test time (skipped when the cross compilers are absent): a
//! small C program with a jump table, a tail call, a function reached only through a pointer
//! table and a no-return helper, built for x64 (.pdata) and i386 (.eh_frame), analysed stripped
//! and scored against the unstripped image's symbols (nm). Also: the lazy API on the same images,
//! and corrupted copies that must analyse without a panic.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use vmmate_x86_funcdisc::lazy::{LazyImage, Lookup};
use vmmate_x86_funcdisc::{Confidence, Options, PeMemory, Sources, analyze};

const SRC: &str = r#"
#include <stdlib.h>
#include <stdio.h>
volatile int sink;
__attribute__((noinline)) int f_dense(int x) {
    switch (x) {
    case 0: return 11; case 1: return sink + 3; case 2: return 17; case 3: return sink * 5;
    case 4: return 29; case 5: return sink ^ 7; case 6: return 41; case 7: return sink - 9;
    case 8: return 53; case 9: return sink + 13; case 10: return 61; case 11: return sink | 1;
    default: return -1;
    }
}
__attribute__((noinline)) int f_leaf(int x) { return x * 3 + sink; }
__attribute__((noinline)) int f_tail(int x) { sink = x; return f_leaf(x + 1); }
static int f_ptr_only(int x) { return x + sink * 2; }
static int f_ptr_only2(int x) { return x - sink; }
int (*volatile f_table[])(int) = { f_ptr_only, f_ptr_only2 };
__attribute__((noinline, noreturn)) void f_noret(int code) { printf("bye %d\n", code); exit(code); }
int main(int argc, char **argv) {
    (void)argv;
    int s = 0;
    for (int i = 0; i < 14; i++) s += f_dense(i) + f_tail(i) + f_table[i & 1](i);
    if (argc > 5) f_noret(s);
    printf("%d\n", s);
    return 0;
}
"#;

struct Built {
    stripped: Vec<u8>,
    syms: HashMap<String, u64>,
}

fn tool(prefix: &str, t: &str) -> String {
    format!("{prefix}-{t}")
}

fn build(prefix: &str, dir: &Path) -> Option<Built> {
    if Command::new(tool(prefix, "gcc"))
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skip: {prefix}-gcc not installed");
        return None;
    }
    let src = dir.join("t.c");
    std::fs::write(&src, SRC).ok()?;
    let exe = dir.join(format!("{prefix}.exe"));
    let ok = Command::new(tool(prefix, "gcc"))
        .args(["-O2", "-fno-inline-functions", "-o"])
        .arg(&exe)
        .arg(&src)
        .status()
        .ok()?
        .success();
    assert!(ok, "{prefix}-gcc failed");
    let st = dir.join(format!("{prefix}.stripped.exe"));
    let ok = Command::new(tool(prefix, "strip"))
        .arg("-o")
        .arg(&st)
        .arg(&exe)
        .status()
        .ok()?
        .success();
    assert!(ok, "strip failed");
    let nm = Command::new(tool(prefix, "nm")).arg(&exe).output().ok()?;
    let mut syms = HashMap::new();
    for l in String::from_utf8_lossy(&nm.stdout).lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() == 3 && matches!(f[1], "T" | "t") {
            let name = f[2].trim_start_matches('_').to_string();
            if let Ok(a) = u64::from_str_radix(f[0], 16) {
                syms.insert(name, a);
            }
        }
    }
    Some(Built {
        stripped: std::fs::read(&st).ok()?,
        syms,
    })
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("funcdisc-{tag}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d
}

fn run(prefix: &str) {
    let dir = scratch(prefix);
    let Some(b) = build(prefix, &dir) else { return };
    let m = PeMemory::from_file(&b.stripped).expect("parse");
    let a = analyze(&m, &Options::default());
    // x64 keeps .pdata; an i386 image has .eh_frame unless its toolchain emits none (Homebrew's
    // i686-w64-mingw32 GCC 16 on macOS writes only .debug_frame, which strip removes):
    // then only calls, exports and hints name functions, as in an MSVC i386 image
    let unwind = m.mode == vmmate_x86_funcdisc::Mode::X64
        || m.pe
            .sections()
            .iter()
            .any(|s| s.name_str().starts_with(b".eh_fram") || s.name_str().starts_with(b"/"));
    if !unwind {
        eprintln!(
            "{prefix}: the stripped image has no .eh_frame; checking the call-reachable path"
        );
    }
    let starts: std::collections::HashSet<u64> = b.syms.values().copied().collect();
    for name in [
        "f_dense",
        "f_leaf",
        "f_tail",
        "f_ptr_only",
        "f_ptr_only2",
        "f_noret",
        "main",
    ] {
        let va = b.syms[name];
        let f = a
            .function(va)
            .unwrap_or_else(|| panic!("{prefix}: {name} at {va:#x} not found"));
        assert!(
            f.confidence >= Confidence::Low,
            "{prefix}: {name} {:?}",
            f.confidence
        );
    }
    let dense = a.cfg(b.syms["f_dense"]).expect("f_dense cfg");
    assert_eq!(dense.tables.len(), 1, "{prefix}: f_dense jump table");
    assert!(dense.tables[0].count >= 12);
    assert!(
        a.function(b.syms["f_noret"])
            .is_some_and(|f| f.flags.contains(vmmate_x86_funcdisc::Flags::NORETURN)),
        "{prefix}: f_noret is no-return"
    );
    // every reported start that is not unknown is a symbol, apart from library code without
    // one (the C runtime's static functions): at least 95 %
    let reported: Vec<u64> = a
        .functions
        .iter()
        .filter(|f| f.confidence > Confidence::Unknown)
        .map(|f| f.entry)
        .collect();
    let hits = reported.iter().filter(|e| starts.contains(e)).count();
    assert!(
        hits * 100 >= reported.len() * 95,
        "{prefix}: precision {hits}/{}",
        reported.len()
    );
    // ...and at least 90 % of the symbols are found (without unwind data, the C runtime's
    // functions that nothing calls cannot be: the program's own functions are checked above)
    let found = starts.iter().filter(|s| a.function(**s).is_some()).count();
    eprintln!("{prefix}: recall {found}/{}", starts.len());
    assert!(
        !unwind || found * 100 >= starts.len() * 90,
        "{prefix}: recall {found}/{}",
        starts.len()
    );
    // unwind data names f_dense on both architectures (.pdata on x64, .eh_frame on i386); without
    // it, main's direct call does
    assert!(a.function(b.syms["f_dense"]).is_some_and(|f| if unwind {
        f.sources.intersects(Sources::UNWIND)
    } else {
        f.sources.intersects(Sources::CALL)
    }));

    // the lazy API answers from the same image without a whole-image pass
    let mut lz = LazyImage::from_file(&b.stripped).expect("lazy");
    if !unwind {
        // no metadata names f_dense: its caller's CFG does, as the runtime meets main first
        lz.cfg(b.syms["main"]);
    }
    let inner = a
        .function(b.syms["f_dense"])
        .map(|f| f.ranges[0])
        .expect("range");
    match lz.function_containing(inner.0 + (inner.1 - inner.0) / 2) {
        Some(Lookup::Function {
            entry,
            confidence,
            cfg,
            ..
        }) => {
            assert_eq!(entry, b.syms["f_dense"]);
            assert!(
                confidence
                    >= if unwind {
                        Confidence::High
                    } else {
                        Confidence::Medium
                    }
            );
            assert_eq!(cfg.tables.len(), 1);
        }
        other => panic!("{prefix}: lazy lookup gave {other:?}"),
    }
    let c = lz.cfg(b.syms["main"]);
    assert!(c.calls.len() >= 3);
    assert!(
        lz.function_containing(m.base).is_none(),
        "headers are not code"
    );

    // corrupted copies: no panic, whatever they decode to
    let mut seed = 0x1234_5678_9abc_def1u64;
    for round in 0..48 {
        let mut d = b.stripped.clone();
        for _ in 0..(1 + round % 9) * 4 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let i = (seed as usize)
                % if round % 3 == 0 {
                    0x400.min(d.len())
                } else {
                    d.len()
                };
            d[i] = (seed >> 32) as u8;
        }
        if round % 5 == 0 {
            d.truncate(d.len() * (round + 1) / 50);
        }
        if let Ok(m) = PeMemory::from_file(&d) {
            let _ = analyze(&m, &Options::default());
            if let Ok(mut lz) = LazyImage::from_file(&d) {
                let _ = lz.function_containing(m.base + 0x1000 + round as u64 * 0x40);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mingw_x64() {
    run("x86_64-w64-mingw32");
}

#[test]
fn mingw_i686() {
    run("i686-w64-mingw32");
}
