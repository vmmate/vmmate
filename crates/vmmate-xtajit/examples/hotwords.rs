//! Weighted host words of a PE's hot blocks: maps an x64 PE at its preferred
//! base, translates each listed guest block with the engine's x64 configuration
//! (`vmmate_xtajit::x64_config`, so `VMMATE_X86_*` switches apply) and prints, per block and in
//! total, the host words weighted by the block's wall-profile samples. Two runs under different
//! switches (or two builds) compare codegen on the code a benchmark actually spends its time in,
//! without running it (no timing, so host load does not matter).
//!
//!   cargo run --release -p vmmate-xtajit --example hotwords -- <file.exe> <blocks.txt>
//!
//! blocks.txt: `<guest address> <samples>` per line, as `VMMATE_X86_WALLPROF`'s
//! `wallprof block` lines give them (other lines are ignored). Addresses must lie in the
//! image at its preferred base (a relocated run's addresses do not match).

use std::os::unix::fs::FileExt;

fn u16_at(b: &[u8], o: usize) -> usize {
    u16::from_le_bytes([b[o], b[o + 1]]) as usize
}

fn u32_at(b: &[u8], o: usize) -> usize {
    u32::from_le_bytes(b[o..o + 4].try_into().expect("4 bytes")) as usize
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(path), Some(list)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: hotwords <file.exe> <blocks.txt>");
        std::process::exit(2);
    };
    let f = std::fs::File::open(path).expect("open");
    let mut h = vec![0u8; 4096];
    f.read_exact_at(&mut h, 0).expect("headers");
    let pe = u32_at(&h, 0x3c);
    assert_eq!(&h[pe..pe + 4], b"PE\0\0");
    let (nsec, optsize) = (u16_at(&h, pe + 6), u16_at(&h, pe + 20));
    let opt = pe + 24;
    assert_eq!(u16_at(&h, opt), 0x20b, "PE32+ only");
    let want = u64::from_le_bytes(h[opt + 24..opt + 32].try_into().expect("8 bytes")) as usize;
    let image = u32_at(&h, opt + 56);
    // SAFETY: a fresh private mapping at the image's preferred base (a hint, checked below).
    let base = unsafe {
        libc::mmap(
            want as *mut libc::c_void,
            image,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(base, libc::MAP_FAILED);
    assert_eq!(
        base as usize, want,
        "the image's preferred base is taken in this process"
    );
    for k in 0..nsec {
        let s = opt + optsize + 40 * k;
        let (vs, va, raw, at) = (
            u32_at(&h, s + 8),
            u32_at(&h, s + 12),
            u32_at(&h, s + 16),
            u32_at(&h, s + 20),
        );
        let n = raw.min(vs).min(image.saturating_sub(va));
        if n == 0 {
            continue;
        }
        // SAFETY: inside the image mapping (n is clamped to it).
        let dst = unsafe { std::slice::from_raw_parts_mut((want + va) as *mut u8, n) };
        f.read_exact_at(dst, at as u64).expect("section");
    }
    let mut cfg = vmmate_xtajit::x64_config();
    if cfg.tso == vmmate_x86::jit::Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        cfg.tso = vmmate_x86::jit::Tso::Rcpc;
    }
    vmmate_xtajit::nan_hw_env(&mut cfg);
    let text = std::fs::read_to_string(list).expect("blocks");
    let (mut weight, mut words, mut weighted, mut missing) = (0u64, 0u64, 0u64, 0u64);
    for l in text.lines() {
        let mut it = l.split_whitespace().skip_while(|w| *w != "block").skip(1);
        let (Some(a), Some(n)) = (it.next(), it.next()) else {
            continue;
        };
        let (Ok(a), Ok(n)) = (
            u64::from_str_radix(a.trim_start_matches("0x"), 16),
            n.parse::<u64>(),
        ) else {
            continue;
        };
        if !(want as u64..(want + image) as u64).contains(&a) {
            missing += n;
            continue;
        }
        let Some(code) = vmmate_x86::jit::block_words(cfg, a) else {
            println!("hotwords: {a:#x} {n} untranslatable");
            missing += n;
            continue;
        };
        let w = code.len() as u64;
        println!("hotwords: {a:#x} samples {n} words {w}");
        weight += n;
        words += w;
        weighted += n * w;
    }
    println!(
        "hotwords: blocks' samples {weight} (outside the image or untranslatable {missing}), words {words}, sample-weighted words per block {:.2}",
        weighted as f64 / weight.max(1) as f64
    );
}
