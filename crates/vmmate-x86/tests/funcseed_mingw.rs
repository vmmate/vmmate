//! TIER3 WP-F against ground truth: a small mingw-w64 C program, built at test time (skipped
//! without the cross compilers), mapped as its loader would (headers and sections at their RVAs,
//! at its preferred base) and indexed by jit/funcseed.rs through vmmate-x86-funcdisc. Every
//! function a unit may form at is a symbol's address (precision), no unit's extent holds another
//! symbol (no unit crosses into another function), and the program's own functions plan units at
//! their entries. x64 on every host; i386 runs where the window below 4 GiB can be mapped, on
//! macOS in the signed runner.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, Config, Jit, UNIT_CAP_DEFAULT, fault, funcseed, smc};
use vmmate_x86::testkit;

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
__attribute__((noinline)) int f_loop(int n) {
    int s = 0;
    for (int i = 0; i < n; i++) { if (i & 1) s += f_leaf(i); else s ^= i; }
    return s;
}
static int f_ptr_only(int x) { return x + sink * 2; }
int (*volatile f_table[])(int) = { f_ptr_only };
__attribute__((noinline, noreturn)) void f_noret(int code) { printf("bye %d\n", code); exit(code); }
int main(int argc, char **argv) {
    (void)argv;
    int s = f_loop(argc + 20);
    for (int i = 0; i < 14; i++) s += f_dense(i) + f_tail(i) + f_table[0](i);
    if (argc > 5) f_noret(s);
    printf("%d\n", s);
    return 0;
}
"#;

/// The program's own functions with a direct caller or unwind data: each plans a unit.
const OWN: &[&str] = &["f_dense", "f_leaf", "f_tail", "f_loop", "f_noret", "main"];

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// A built image: its bytes and its function symbols (name, VA).
type Built = (Vec<u8>, Vec<(String, u64)>);

/// Build SRC with `{prefix}-gcc -O2`, or None without the compiler.
fn build(prefix: &str) -> Option<Built> {
    let dir = std::env::temp_dir().join(format!("funcseed-{prefix}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let (src, exe) = (dir.join("p.c"), dir.join("p.exe"));
    std::fs::write(&src, SRC).ok()?;
    let gcc = Command::new(format!("{prefix}-gcc"))
        .args(["-O2", "-o"])
        .arg(&exe)
        .arg(&src)
        .status();
    if !gcc.is_ok_and(|s| s.success()) {
        eprintln!("{prefix}-gcc unavailable or failed: skipped");
        return None;
    }
    let nm = Command::new(format!("{prefix}-nm"))
        .arg(&exe)
        .output()
        .ok()?;
    let syms = String::from_utf8_lossy(&nm.stdout)
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let (va, kind, name) = (w.next()?, w.next()?, w.next()?);
            let name = name
                .strip_prefix('_')
                .filter(|_| prefix.starts_with("i686"))
                .unwrap_or(name);
            (matches!(kind, "t" | "T") && !name.starts_with('.'))
                .then(|| Some((name.to_string(), u64::from_str_radix(va, 16).ok()?)))
                .flatten()
        })
        .collect();
    let bytes = std::fs::read(&exe).ok()?;
    let _ = std::fs::remove_dir_all(PathBuf::from(&dir));
    Some((bytes, syms))
}

/// Map `pe` at its preferred base as its loader would (no relocations needed there): the base.
fn map(pe: &[u8]) -> u64 {
    let lfanew = u32_at(pe, 60) as usize;
    let nsec = u16_at(pe, lfanew + 6) as usize;
    let opt = lfanew + 24;
    let pe64 = u16_at(pe, opt) == 0x20b;
    let base = if pe64 {
        u64::from_le_bytes(pe[opt + 24..opt + 32].try_into().unwrap())
    } else {
        u32_at(pe, opt + 28) as u64
    };
    let size = u32_at(pe, opt + 56) as usize;
    let headers = u32_at(pe, opt + 60) as usize;
    let map_len = size.next_multiple_of(smc::page_size() as usize);
    let p = testkit::map_fixed(base, map_len).unwrap_or_else(|| panic!("{base:#x} is taken"));
    // SAFETY: [p, p+size) lies inside the mapping just made.
    let img = unsafe { std::slice::from_raw_parts_mut(p as *mut u8, size) };
    img[..headers].copy_from_slice(&pe[..headers]);
    let sec = opt + u16_at(pe, lfanew + 20) as usize;
    for k in 0..nsec {
        let s = sec + 40 * k;
        let rva = u32_at(pe, s + 12) as usize;
        let (raw, at) = (u32_at(pe, s + 16) as usize, u32_at(pe, s + 20) as usize);
        let n = raw
            .min(size.saturating_sub(rva))
            .min(pe.len().saturating_sub(at));
        img[rva..rva + n].copy_from_slice(&pe[at..at + n]);
    }
    base
}

fn check(prefix: &str, precision_min: usize) {
    let _g = testkit::lock();
    let Some((pe, syms)) = build(prefix) else {
        return;
    };
    let base = map(&pe);
    funcseed::test_reset();
    // the first miss in the image queues it for the worker
    assert_eq!(funcseed::test_plan(base + 0x1000), None);
    assert!(
        funcseed::test_idle(Duration::from_secs(60)),
        "{prefix}: indexing timed out"
    );
    let entries = funcseed::test_entries(base).unwrap_or_else(|| {
        panic!(
            "{prefix}: not indexed at {base:#x}: {}",
            funcseed::test_summary()
        )
    });
    let truth: BTreeSet<u64> = syms.iter().map(|s| s.1).collect();
    let hits = entries.iter().filter(|e| truth.contains(&e.0)).count();
    let crossings: Vec<String> = entries
        .iter()
        .filter_map(|(entry, ext)| {
            let inside: Vec<&(String, u64)> = syms
                .iter()
                .filter(|s| s.1 > ext.start && s.1 < ext.end && s.1 != *entry)
                .collect();
            (!inside.is_empty()).then(|| format!("{entry:#x} {ext:x?} holds {inside:x?}"))
        })
        .collect();
    eprintln!(
        "{prefix}: {} plannable functions, {hits} at a symbol ({} symbols); crossings {}; {}",
        entries.len(),
        truth.len(),
        crossings.len(),
        funcseed::test_summary()
    );
    assert!(!entries.is_empty(), "{prefix}: nothing indexed");
    assert!(
        hits * 100 >= entries.len() * precision_min,
        "{prefix}: precision {hits}/{}",
        entries.len()
    );
    assert!(crossings.is_empty(), "{prefix}: {crossings:#?}");
    for name in OWN {
        let va = syms
            .iter()
            .find(|s| s.0 == *name)
            .unwrap_or_else(|| panic!("{prefix}: no symbol {name}"))
            .1;
        let p = funcseed::test_plan(va);
        assert!(
            p.as_ref().is_some_and(|r| r.start == va && r.end > va),
            "{prefix}: {name} at {va:#x} plans {p:x?}"
        );
        // a miss inside the function plans nothing
        assert_eq!(funcseed::test_plan(va + 1), None, "{prefix}: inside {name}");
    }
    let end = base + u32_at(&pe, u32_at(&pe, 60) as usize + 24 + 56) as u64;
    units_form_over_functions(prefix, &syms, &entries, end);
}

/// WP-D's `form` takes its plan from the index (880 I1): a unit forms at a discovered function's
/// entry over that function's extent, a miss inside it keeps blocks, and the same code copied
/// outside every image (no index), or written into the image's last page after indexing where
/// the index holds no function (an unpacker's, 880 W1), still forms a unit over WP-D's window.
fn units_form_over_functions(
    prefix: &str,
    syms: &[(String, u64)],
    entries: &[(u64, Range<u64>)],
    end: u64,
) {
    smc::enable();
    fault::install_guest_faults();
    let cfg = Config {
        bits32: prefix.starts_with("i686"),
        unit_cap: UNIT_CAP_DEFAULT,
        ..Config::default()
    };
    let mut j = Jit::new(cfg);
    let at = |name: &str| syms.iter().find(|s| s.0 == name).unwrap().1;
    for name in OWN {
        let va = at(name);
        let ext = entries.iter().find(|e| e.0 == va).map(|e| e.1.clone());
        assert!(ext.is_some(), "{prefix}: {name} is not an indexed entry");
        assert_eq!(
            funcseed::test_plan_unit(&j, va, &cfg),
            Ok(Some((va, ext, UNIT_CAP_DEFAULT))),
            "{prefix}: {name}'s unit"
        );
        assert_eq!(
            funcseed::test_plan_unit(&j, va + 1, &cfg),
            Ok(None),
            "{prefix}: inside {name}"
        );
    }
    let looped = at("f_loop");
    let u0 = jit::UNITS_FORMED.load(Relaxed);
    jit::test_translate_words(&mut j, looped).expect("f_loop translates");
    assert!(
        jit::UNITS_FORMED.load(Relaxed) > u0,
        "{prefix}: no unit formed at f_loop"
    );
    // the fallback: f_loop's bytes outside every image
    let ext = entries.iter().find(|e| e.0 == looped).unwrap().1.clone();
    let n = (ext.end - looped) as usize;
    let m = if cfg.bits32 {
        // (32-bit code runs below 4 GiB only: no unit forms above it)
        testkit::map_fixed(0x5000_0000, 0x10000).expect("the low copy's pages are taken")
    } else {
        // SAFETY: a fresh anonymous mapping of our own.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x10000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    };
    let copy = m + 0x8000;
    // SAFETY: f_loop's extent lies in the mapped image, the copy in our mapping.
    unsafe { std::ptr::copy_nonoverlapping(looped as *const u8, copy as *mut u8, n.min(0x8000)) };
    assert_eq!(
        funcseed::test_plan_unit(&j, copy, &cfg),
        Err(()),
        "{prefix}: no index outside the image"
    );
    let u0 = jit::UNITS_FORMED.load(Relaxed);
    jit::test_translate_words(&mut j, copy).expect("the copy translates");
    assert!(
        jit::UNITS_FORMED.load(Relaxed) > u0,
        "{prefix}: no unit formed over the fallback window"
    );
    let spot = end - 0x1000;
    // SAFETY: the image's last page, mapped writable by `map`; f_loop's bytes as above.
    unsafe { std::ptr::copy_nonoverlapping(looped as *const u8, spot as *mut u8, n.min(0xc00)) };
    assert_eq!(
        funcseed::test_plan_unit(&j, spot, &cfg),
        Err(()),
        "{prefix}: code written after indexing at {spot:#x}"
    );
    let u0 = jit::UNITS_FORMED.load(Relaxed);
    jit::test_translate_words(&mut j, spot).expect("the written code translates");
    assert!(
        jit::UNITS_FORMED.load(Relaxed) > u0,
        "{prefix}: no unit formed over code written after indexing"
    );
}

#[test]
fn mingw_x64_seeds_match_symbols() {
    check("x86_64-w64-mingw32", 99);
}

#[test]
fn mingw_i686_seeds_match_symbols() {
    if testkit::skip_i386() {
        return;
    }
    check("i686-w64-mingw32", 99);
}
