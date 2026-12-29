//! Fuzz-style robustness: mutate real PEs with a deterministic PRNG and run every parser, the
//! relocator and the planner on the result. Untrusted input must never panic, hang or allocate
//! without bound; errors are fine. `VMMATE_PE_FUZZ_ITERS` scales the run (default 3000/input).

mod common;

use std::collections::BTreeMap;

use common::{Rng, engine_schema, read_closure, wine_dir};
use vmmate_pe::exports::Exports;
use vmmate_pe::image::dir;
use vmmate_pe::imports::{DelayImports, Imports};
use vmmate_pe::map::map_image;
use vmmate_pe::plan::{Config, Dir, Limits, Planner};
use vmmate_pe::reloc::{Relocs, relocate};
use vmmate_pe::{Pe, loadcfg, tls};

fn iters() -> usize {
    std::env::var("VMMATE_PE_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000)
}

/// Run every table walker; returns a small checksum so the work is not optimised away.
fn exercise(bytes: &[u8], rng: &mut Rng) -> usize {
    let Ok(pe) = Pe::parse(bytes) else { return 0 };
    let mut n = 0;
    for d in Imports::new(&pe).take(64) {
        let Ok(d) = d else { break };
        n += d.thunks(&pe).take(4096).filter(|t| t.is_ok()).count();
    }
    for d in DelayImports::new(&pe).take(64) {
        let Ok(d) = d else { break };
        n += d.thunks(&pe).take(4096).filter(|t| t.is_ok()).count();
    }
    if let Ok(Some(ex)) = Exports::new(&pe) {
        n += ex.iter_named().take(4096).filter(|e| e.is_ok()).count();
        for _ in 0..16 {
            let _ = ex.by_ordinal(rng.next() as u32 & 0xffff);
            let _ = ex.by_name(b"GetProcAddress", Some(rng.next() as u16));
        }
    }
    if let Ok(Some(r)) = Relocs::new(&pe) {
        n += r.take(1 << 16).filter(|r| r.is_ok()).count();
    }
    let _ = tls::parse(&pe);
    let _ = loadcfg::parse(&pe);
    let _ = vmmate_pe::arm64x::values(&pe);
    let _ = vmmate_pe::arm64x::ec_view(&pe);
    if rng.below(8) == 0
        && let Ok(mut img) = map_image(&pe, 64 << 20)
    {
        let _ = relocate(&pe, &mut img, pe.image_base.wrapping_add(0x10_0000));
        if let Ok(m) = Pe::parse_mapped(&img) {
            n += Imports::new(&m).take(64).count();
        }
    }
    n
}

/// Offsets worth hitting: headers, the directory tables and their targets.
fn hot_offsets(bytes: &[u8]) -> Vec<usize> {
    let mut v: Vec<usize> = (0..0x400.min(bytes.len())).collect();
    if let Ok(pe) = Pe::parse(bytes) {
        for i in [
            dir::EXPORT,
            dir::IMPORT,
            dir::BASERELOC,
            dir::TLS,
            dir::LOAD_CONFIG,
            dir::DELAY_IMPORT,
        ] {
            if let Some(d) = pe.dir(i)
                && let Ok(off) = pe.rva_to_off(d.rva, 0, "fuzz")
            {
                v.extend(off..(off + d.size as usize).min(off + 256).min(bytes.len()));
            }
        }
    }
    v
}

/// Mutate `b` in place; returns the undo log and the length to use (truncation is a shorter
/// slice). Mutating in place keeps multi-megabyte inputs cheap to fuzz.
fn mutate(b: &mut [u8], hot: &[usize], rng: &mut Rng) -> (Vec<(usize, u8)>, usize) {
    let mut undo = Vec::new();
    let set = |b: &mut [u8], i: usize, v: u8, undo: &mut Vec<(usize, u8)>| {
        if i < b.len() {
            undo.push((i, b[i]));
            b[i] = v;
        }
    };
    let mut len = b.len();
    match rng.below(6) {
        0 => {
            let i = rng.below(b.len());
            set(b, i, rng.next() as u8, &mut undo);
        }
        1 | 2 => {
            for _ in 0..1 + rng.below(4) {
                let i = hot[rng.below(hot.len())];
                set(b, i, rng.next() as u8, &mut undo);
            }
        }
        3 => {
            // a whole u32 in a hot spot: RVAs, sizes and counts
            let i = hot[rng.below(hot.len())] & !3;
            let v = match rng.below(4) {
                0 => 0,
                1 => u32::MAX,
                2 => rng.next() as u32 & 0xffff,
                _ => rng.next() as u32,
            };
            for (k, byte) in v.to_le_bytes().into_iter().enumerate() {
                set(b, i + k, byte, &mut undo);
            }
        }
        4 => len = rng.below(b.len()),
        _ => {
            let i = hot[rng.below(hot.len())];
            let v = b[rng.below(b.len())];
            set(b, i, v, &mut undo);
        }
    }
    (undo, len)
}

fn restore(b: &mut [u8], undo: Vec<(usize, u8)>) {
    for (i, v) in undo.into_iter().rev() {
        b[i] = v;
    }
}

fn inputs() -> BTreeMap<String, Vec<u8>> {
    let mut m = BTreeMap::new();
    for arch in ["x86_64", "i386"] {
        if let Some(d) = wine_dir(arch) {
            for (n, b) in read_closure(&d, &["kernel32.dll"], &engine_schema(&d)) {
                m.insert(format!("{arch}/{n}"), b);
            }
            if let Ok(b) = std::fs::read(d.join("notepad.exe")) {
                m.insert(format!("{arch}/notepad.exe"), b);
            }
        }
    }
    m
}

#[test]
fn mutated_real_pes_never_panic() {
    let ins = inputs();
    if ins.is_empty() {
        eprintln!("SKIP: no Wine PE fixtures");
        return;
    }
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut work = 0;
    let mut parsed = 0;
    for (name, orig) in &ins {
        let hot = hot_offsets(orig);
        let mut buf = orig.clone();
        for _ in 0..iters() {
            let (undo, len) = mutate(&mut buf, &hot, &mut rng);
            if Pe::parse(&buf[..len]).is_ok() {
                parsed += 1;
            }
            work += exercise(&buf[..len], &mut rng);
            restore(&mut buf, undo);
        }
        assert!(buf == *orig);
        eprintln!("{name}: {} bytes, {} hot offsets", orig.len(), hot.len());
    }
    eprintln!(
        "{} inputs x {} mutations: {parsed} still parse, work {work}",
        ins.len(),
        iters()
    );
    assert!(parsed > 0);
}

/// The planner on a system set where one image (rotating) is mutated: never panics, always
/// terminates, and whatever plan it produces still satisfies the invariants.
#[test]
fn planner_survives_mutated_dependencies() {
    let Some(d) = wine_dir("x86_64") else { return };
    let apiset = engine_schema(&d);
    let files = read_closure(&d, &["notepad.exe", "ntdll.dll", "kernel32.dll"], &apiset);
    let names: Vec<&String> = files.keys().collect();
    let hots: BTreeMap<&String, Vec<usize>> =
        files.iter().map(|(n, b)| (n, hot_offsets(b))).collect();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let rounds = (iters() / 5).max(50);
    for round in 0..rounds {
        let victim = names[round % names.len()];
        let mut mutated = files[victim].clone();
        let (_, len) = mutate(&mut mutated, &hots[victim], &mut rng);
        mutated.truncate(len);
        let mut dirx = Dir::new("system32");
        for (n, b) in &files {
            dirx.insert(n, if n == victim { &mutated } else { b });
        }
        let dirs = [dirx];
        let cfg = Config {
            dirs: &dirs,
            search: vec![0],
            system: 0,
            known_dlls: vec![],
            apiset: &apiset,
            limits: Limits::default(),
        };
        let mut p = Planner::new(&cfg);
        let exe: &[u8] = if victim == "notepad.exe" {
            &mutated
        } else {
            &files["notepad.exe"]
        };
        if p.process_init("notepad.exe", exe, "ntdll.dll", &["kernel32.dll"])
            .is_ok()
        {
            let v = p.verify();
            assert!(v.is_empty(), "round {round} ({victim}): {v:?}");
            let _ = p.load_library("user32.dll");
            assert!(
                p.verify().is_empty(),
                "round {round} ({victim}) after LoadLibrary"
            );
        }
    }
}
