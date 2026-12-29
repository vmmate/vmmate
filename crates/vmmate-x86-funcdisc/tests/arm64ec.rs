//! ARM64EC images (and the ARM64EC view of an ARM64X hybrid) are machine AMD64 but hold arm64
//! code: only the AMD64 ranges of the CHPE code map may be decoded as x64. A synthetic mapped
//! image: arm64 code at 0x1000 (an ARM64EC range) and x64 code at 0x2000 (an AMD64 range, with
//! the entry point, which tail-jumps into the arm64 code).

use std::path::PathBuf;
use std::process::Command;

use vmmate_x86_funcdisc::cfg::Limits;
use vmmate_x86_funcdisc::lazy::{LazyImage, Lookup};
use vmmate_x86_funcdisc::{Confidence, Flags, Options, PeMemory, Sources, analyze};

const BASE: u64 = 0x1_8000_0000;
const EC_CODE: u32 = 0x1000;
const X64_CODE: u32 = 0x2000;
const RDATA: u32 = 0x3000;
const LOAD_CONFIG: u32 = RDATA;
const CHPE: u32 = RDATA + 0x200;
const CODE_MAP: u32 = RDATA + 0x300;

fn put(img: &mut [u8], at: u32, bytes: &[u8]) {
    img[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
}

fn put32(img: &mut [u8], at: u32, v: u32) {
    put(img, at, &v.to_le_bytes());
}

fn put64(img: &mut [u8], at: u32, v: u64) {
    put(img, at, &v.to_le_bytes());
}

/// A mapped (RVA-layout) PE32+ image, machine AMD64, with the given CHPE code map entries.
fn image(code_map: &[(u32, u32)], code_map_count: u32) -> Vec<u8> {
    let mut img = vec![0u8; 0x4000];
    put(&mut img, 0, b"MZ");
    put32(&mut img, 0x3c, 0x80);
    let pe = 0x80u32;
    put(&mut img, pe, b"PE\0\0");
    let coff = pe + 4;
    put(&mut img, coff, &0x8664u16.to_le_bytes());
    put(&mut img, coff + 2, &2u16.to_le_bytes());
    put(&mut img, coff + 16, &0xf0u16.to_le_bytes());
    put(&mut img, coff + 18, &0x2022u16.to_le_bytes());
    let opt = coff + 20;
    put(&mut img, opt, &0x20bu16.to_le_bytes());
    put32(&mut img, opt + 16, X64_CODE);
    put64(&mut img, opt + 24, BASE);
    put32(&mut img, opt + 32, 0x1000);
    put32(&mut img, opt + 36, 0x200);
    put(&mut img, opt + 40, &6u16.to_le_bytes());
    put(&mut img, opt + 48, &6u16.to_le_bytes());
    put32(&mut img, opt + 56, 0x4000);
    put32(&mut img, opt + 60, 0x400);
    put(&mut img, opt + 68, &3u16.to_le_bytes());
    put64(&mut img, opt + 72, 0x10_0000);
    put64(&mut img, opt + 80, 0x1000);
    put64(&mut img, opt + 88, 0x10_0000);
    put64(&mut img, opt + 96, 0x1000);
    put32(&mut img, opt + 108, 16);
    let dirs = opt + 112;
    put32(&mut img, dirs + 10 * 8, LOAD_CONFIG);
    put32(&mut img, dirs + 10 * 8 + 4, 0x100);
    let sec = opt + 0xf0;
    for (i, (name, rva, size, chars)) in [
        (b".text\0\0\0", EC_CODE, 0x2000u32, 0x6000_0020u32),
        (b".rdata\0\0", RDATA, 0x1000, 0x4000_0040),
    ]
    .into_iter()
    .enumerate()
    {
        let s = sec + i as u32 * 40;
        put(&mut img, s, name);
        put32(&mut img, s + 8, size);
        put32(&mut img, s + 12, rva);
        put32(&mut img, s + 16, size);
        put32(&mut img, s + 20, rva);
        put32(&mut img, s + 36, chars);
    }
    put32(&mut img, LOAD_CONFIG, 0x100);
    put64(&mut img, LOAD_CONFIG + 0xc8, BASE + CHPE as u64);
    put32(&mut img, CHPE, 1);
    put32(&mut img, CHPE + 4, CODE_MAP);
    put32(&mut img, CHPE + 8, code_map_count);
    for (i, &(start, len)) in code_map.iter().enumerate() {
        put32(&mut img, CODE_MAP + i as u32 * 8, start);
        put32(&mut img, CODE_MAP + i as u32 * 8 + 4, len);
    }
    // arm64 (as x64 bytes these decode: push rbp; mov rbp, rsp; call +5; pop rbp; ret)
    put(
        &mut img,
        EC_CODE,
        &[0x55, 0x48, 0x89, 0xe5, 0xe8, 0x05, 0, 0, 0, 0x5d, 0xc3],
    );
    // x64 (the entry): push rbp; mov rbp, rsp; call 0x2010; pop rbp; jmp 0x1000 (into arm64
    // code, as a hybrid thunk does) / 0x2010: mov eax, 1; ret
    let back = (EC_CODE as i32 - (X64_CODE as i32 + 15)).to_le_bytes();
    put(
        &mut img,
        X64_CODE,
        &[0x55, 0x48, 0x89, 0xe5, 0xe8, 0x07, 0, 0, 0, 0x5d, 0xe9],
    );
    put(&mut img, X64_CODE + 11, &back);
    put(&mut img, X64_CODE + 0x10, &[0xb8, 1, 0, 0, 0, 0xc3]);
    img
}

const MAP: [(u32, u32); 2] = [(EC_CODE | 1, 0x1000), (X64_CODE | 2, 0x1000)];

#[test]
fn only_amd64_ranges_are_code() {
    let img = image(&MAP, 2);
    let m = PeMemory::from_mapped(&img, BASE).expect("pe");
    assert_eq!(m.exec, vec![(BASE + X64_CODE as u64, BASE + 0x3000)]);
    let a = analyze(&m, &Options::default());
    assert!(a.function(BASE + X64_CODE as u64).is_some());
    assert!(a.function(BASE + X64_CODE as u64 + 0x10).is_some());
    assert!(
        a.cfgs
            .values()
            .all(|c| c.blocks.iter().all(|b| b.start >= BASE + X64_CODE as u64))
    );
    assert!(
        a.functions
            .iter()
            .all(|f| f.entry >= BASE + X64_CODE as u64),
        "a function in arm64 code: {:x?}",
        a.functions.iter().map(|f| f.entry).collect::<Vec<_>>()
    );
    let mut lz = LazyImage::from_mapped(&img, BASE).expect("lazy");
    assert!(lz.function_containing(BASE + EC_CODE as u64).is_none());
    assert!(matches!(
        lz.function_containing(BASE + X64_CODE as u64 + 4),
        Some(Lookup::Function { entry, .. }) if entry == BASE + X64_CODE as u64
    ));
}

/// An ASLR-relocated DLL: the loader moved it from its header's ImageBase and relocated the load
/// config's CHPE pointer for the new base. The code map must still be found.
#[test]
fn relocated_image_keeps_the_code_map() {
    const MOVED: u64 = 0x7ff6_1234_0000;
    let mut img = image(&MAP, 2);
    put64(&mut img, LOAD_CONFIG + 0xc8, MOVED + CHPE as u64);
    let m = PeMemory::from_mapped(&img, MOVED).expect("pe");
    assert_eq!(m.exec, vec![(MOVED + X64_CODE as u64, MOVED + 0x3000)]);
    let a = analyze(&m, &Options::default());
    assert!(
        a.functions
            .iter()
            .all(|f| f.entry >= MOVED + X64_CODE as u64)
    );
}

/// A load base so high that base + RVA would wrap is refused, never a panic or a wrapped VA.
#[test]
fn base_near_the_top_of_the_address_space_is_refused() {
    let img = image(&MAP, 2);
    assert!(PeMemory::from_mapped(&img, u64::MAX - 0xffff).is_err());
    let mut file = img.clone();
    put64(&mut file, 0x80 + 24 + 24, 0xffff_ffff_ffff_0000);
    assert!(PeMemory::from_mapped(&file, 0xffff_ffff_ffff_0000).is_err());
}

/// The x64 unwind entries of an ARM64EC image are in its exception directory; the metadata's
/// ExtraRFETable holds the arm64 ones (8 bytes each, as lld emits), never read as x64 entries.
#[test]
fn x64_unwind_entries_come_from_the_exception_directory() {
    const UNWIND: u32 = RDATA + 0x400;
    const RFE: u32 = RDATA + 0x500;
    const EXC: u32 = RDATA + 0x600;
    let mut img = image(&MAP, 2);
    put(&mut img, UNWIND, &[1, 0, 0, 0]);
    put32(&mut img, CHPE + 0x40, RFE);
    put32(&mut img, CHPE + 0x44, 12);
    for (i, v) in [X64_CODE + 0x10, X64_CODE + 0x16, UNWIND]
        .into_iter()
        .enumerate()
    {
        put32(&mut img, EXC + i as u32 * 4, v);
    }
    // ExtraRFETable bytes that, read as an x64 entry, would name 0x2020
    for (i, v) in [X64_CODE + 0x20, X64_CODE + 0x26, UNWIND]
        .into_iter()
        .enumerate()
    {
        put32(&mut img, RFE + i as u32 * 4, v);
    }
    put32(&mut img, 0x80 + 24 + 112 + 3 * 8, EXC);
    put32(&mut img, 0x80 + 24 + 112 + 3 * 8 + 4, 12);
    let m = PeMemory::from_mapped(&img, BASE).expect("pe");
    let a = analyze(&m, &Options::default());
    let f = a
        .function(BASE + X64_CODE as u64 + 0x10)
        .expect("x64 function");
    assert!(f.sources.contains(Sources::PDATA), "{:?}", f.sources);
    assert!(a.function(BASE + X64_CODE as u64 + 0x20).is_none());
}

/// The same on a real ARM64EC DLL, built by llvm-mingw at test time (skipped without it; set
/// LLVM_MINGW or put its bin/ on PATH): its x64 object has a non-leaf function, so the exception
/// directory holds one x64 entry, and ExtraRFETable the arm64 ones.
#[test]
fn llvm_mingw_arm64ec_dll_reads_x64_unwind() {
    let bin = std::env::var_os("LLVM_MINGW").map(|d| PathBuf::from(d).join("bin"));
    let cc = |arch: &str| {
        let name = format!("{arch}-w64-mingw32-clang");
        bin.as_ref()
            .map_or_else(|| PathBuf::from(&name), |b| b.join(&name))
    };
    if Command::new(cc("arm64ec"))
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skip: arm64ec-w64-mingw32-clang not installed");
        return;
    }
    let d = std::env::temp_dir().join(format!("funcdisc-ec-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("x64part.c"),
        "int x64_add(int a, int b) { return a + b; }\n\
         int x64_call(int (*volatile f)(int, int), int a) { int r = f(a, 1); return f(r, a) + 1; }\n",
    )
    .unwrap();
    std::fs::write(
        d.join("ecpart.c"),
        "int x64_add(int, int); int x64_call(int (*volatile)(int, int), int);\n\
         __declspec(dllexport) int ec_entry(int a) { return x64_call(x64_add, a); }\n",
    )
    .unwrap();
    let ok = Command::new(cc("x86_64"))
        .current_dir(&d)
        .args(["-O2", "-c", "x64part.c", "-o", "x64part.o"])
        .status()
        .unwrap()
        .success();
    assert!(ok, "x86_64 compile failed");
    let ok = Command::new(cc("arm64ec"))
        .current_dir(&d)
        .args(["-O2", "-shared", "ecpart.c", "x64part.o", "-o", "ec.dll"])
        .status()
        .unwrap()
        .success();
    assert!(ok, "arm64ec link failed");
    let img = std::fs::read(d.join("ec.dll")).unwrap();
    let _ = std::fs::remove_dir_all(&d);
    let m = PeMemory::from_file(&img).expect("pe");
    assert!(!m.exec.is_empty());
    let a = analyze(&m, &Options::default());
    let in_x64 = |va: u64| m.exec.iter().any(|&(s, e)| va >= s && va < e);
    assert!(
        a.functions.iter().all(|f| in_x64(f.entry)),
        "a function outside the AMD64 ranges"
    );
    assert_eq!(
        a.functions
            .iter()
            .filter(|f| f.sources.contains(Sources::PDATA))
            .count(),
        1,
        "{:x?}",
        a.functions
            .iter()
            .map(|f| (f.entry, f.sources))
            .collect::<Vec<_>>()
    );
}

#[test]
fn without_chpe_metadata_everything_executable_is_code() {
    let mut img = image(&MAP, 2);
    put64(&mut img, LOAD_CONFIG + 0xc8, 0);
    let m = PeMemory::from_mapped(&img, BASE).expect("pe");
    assert_eq!(m.exec, vec![(BASE + EC_CODE as u64, BASE + 0x3000)]);
}

#[test]
fn unreadable_code_map_leaves_no_code() {
    let img = image(&MAP, 0x1000_0000);
    let m = PeMemory::from_mapped(&img, BASE).expect("pe");
    assert!(m.exec.is_empty());
    assert!(analyze(&m, &Options::default()).functions.is_empty());
}

/// An exhausted image-wide work budget stops building CFGs and says so.
#[test]
fn work_budget_is_reported() {
    let img = image(&MAP, 2);
    let m = PeMemory::from_mapped(&img, BASE).expect("pe");
    let opts = Options {
        max_work_insns: 1,
        ..Options::default()
    };
    let a = analyze(&m, &opts);
    assert!(a.stats.out_of_budget);
    assert!(a.stats.cfg_builds <= 1);
}

/// Overlapping and repeated AMD64 code map entries are merged before they cut the sections.
#[test]
fn overlapping_code_map_ranges_merge() {
    let map = [
        (EC_CODE | 1, 0x1000),
        (X64_CODE | 2, 0x800),
        ((X64_CODE + 0x400) | 2, 0xc00),
        (X64_CODE | 2, 0x100),
    ];
    let img = image(&map, map.len() as u32);
    let m = PeMemory::from_mapped(&img, BASE).expect("pe");
    assert_eq!(m.exec, vec![(BASE + X64_CODE as u64, BASE + 0x3000)]);
}

/// A walk cut off at the instruction limit is Low, even for the entry point (metadata, High).
#[test]
fn truncated_function_is_low() {
    let img = image(&MAP, 2);
    let m = PeMemory::from_mapped(&img, BASE).expect("pe");
    let opts = Options {
        limits: Limits {
            max_insns: 2,
            ..Limits::default()
        },
        ..Options::default()
    };
    let a = analyze(&m, &opts);
    let f = a.function(BASE + X64_CODE as u64).expect("entry");
    assert!(f.flags.contains(Flags::TRUNCATED));
    assert_eq!(f.confidence, Confidence::Low);
}
