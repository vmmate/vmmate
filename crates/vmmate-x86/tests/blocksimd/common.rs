//! OPT-X64 BLOCKSIMD (Config::max_block_insts_simd): straight-line
//! SSE/AVX2 runs translate as one block of up to 256 guest instructions instead of cuts at 64.
//! Every case runs in the interpreter (the oracle) and in the JIT under the including crate's
//! `configs()`: the BLOCKSIMD lever sets here (tests/blocksimd/main.rs), the engine's own x64
//! Config in vmmate-xtajit's tests/blocksimd_engine.rs:
//! - long kernels (100-300 instructions) end in the interpreter's state, all 16 YMM upper halves
//!   and memory included;
//! - a fault at a load before, at and after positions 63, 64 and 65 and near the end reports the
//!   interpreter helper's state (every YMM upper half, RFLAGS);
//! - such a kernel is one block that loads and stores each upper half at most once (no flush
//!   and reload around 63-65), while a scalar tail, x87 code or a call keep the old cut;
//! - a long block past its host-code bound or out of a branch's reach is translated again at
//!   `max_block_insts`, and still runs exactly.
//!
//! x64 only. Its own test binary: the guest fault handler is process-wide.

use super::configs;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{BLOCK_LONG, BLOCK_LONG_GIVEUP, Config, Jit, fault};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

/// Integer flag producers a kernel mixes in.
const INTEGER: &[&str] = &[
    "add $16,%rsi",
    "sub %ecx,%eax",
    "cmp $7,%r9d",
    "xor %r10d,%r11d",
];

/// One kernel instruction from `rng`: VEX.256 and VEX.128 integer and float forms (register
/// and memory), legacy SSE, loads from RSI, stores to RDI, and now and then an integer flag
/// producer, never two in a row (so every 16-instruction window holds vector work).
fn inst(rng: &mut Rng, prev_int: bool) -> (String, bool) {
    let k = if prev_int {
        1 + rng.below(13)
    } else {
        rng.below(14)
    };
    let (a, b, c) = (rng.below(16), rng.below(16), rng.below(16));
    let ld = 16 * rng.below(120);
    let s = match k {
        0 => INTEGER[rng.below(INTEGER.len() as u64) as usize].to_string(),
        1 => format!("vpaddd %ymm{a},%ymm{b},%ymm{c}"),
        2 => format!("vpxor %ymm{a},%ymm{b},%ymm{c}"),
        3 => format!("vpermq $0x4e,%ymm{a},%ymm{c}"),
        4 => format!("vpshufb %ymm{a},%ymm{b},%ymm{c}"),
        5 => format!("vaddps %ymm{a},%ymm{b},%ymm{c}"),
        6 => format!("vmulps {ld}(%rsi),%ymm{b},%ymm{c}"),
        7 => format!("vmovdqu {ld}(%rsi),%ymm{c}"),
        8 => format!("vmovdqu %ymm{a},{ld}(%rdi)"),
        9 => format!("vpaddw %xmm{a},%xmm{b},%xmm{c}"),
        10 => format!("paddd %xmm{a},%xmm{c}"),
        11 => format!("pshufd $0x1b,%xmm{a},%xmm{c}"),
        12 => format!("movdqu {ld}(%rsi),%xmm{c}"),
        _ => format!("vpsrld $3,%ymm{a},%ymm{c}"),
    };
    (s, k == 0)
}

/// A kernel of `n` instructions from `seed`.
fn kernel(n: usize, seed: u64) -> Vec<String> {
    let mut rng = Rng(0x0062_6c6b ^ seed.wrapping_mul(0x9e37_79b9));
    let mut v = Vec::with_capacity(n);
    let mut prev_int = false;
    for _ in 0..n {
        let (s, int) = inst(&mut rng, prev_int);
        prev_int = int;
        v.push(s);
    }
    v
}

/// The kernel assembled with a label before each instruction: (code, offset of each
/// instruction and, last, of the end).
fn asm(insts: &[String]) -> (Vec<u8>, Vec<usize>) {
    let mut src = String::from("_t:\n");
    for (k, i) in insts.iter().enumerate() {
        src += &format!("_i{k}:\n{}\n", i.replace("; ", "\n"));
    }
    src += "_e:\nnop\n_z:\n";
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}"));
    let t = o.sym("t");
    let mut at: Vec<usize> = (0..insts.len())
        .map(|k| o.sym(&format!("i{k}")) - t)
        .collect();
    at.push(o.sym("e") - t);
    (o.text[t..o.sym("z")].to_vec(), at)
}

fn start(rng: &mut Rng, data: &mut Vec<u8>) -> CpuState {
    data.clear();
    while data.len() < 0x2000 {
        let v = match rng.below(3) {
            0 => rng.u64(),
            1 => {
                (0x3f80_0000 + rng.below(0x0100_0000))
                    | (0x3f80_0000 + rng.below(0x0100_0000)) << 32
            }
            _ => 0x7fc0_0000_3f80_0000,
        };
        data.extend_from_slice(&v.to_le_bytes());
    }
    let w = testkit::window();
    let mut c = CpuState::new();
    for k in 0..16 {
        c.gpr[k] = rng.u64();
        c.xmm[k] = [rng.u64(), rng.u64()];
        c.ymmh[k] = [rng.u64(), rng.u64()];
    }
    c.gpr[reg::RSI] = w.data;
    c.gpr[reg::RDI] = w.data + 0x1000;
    c.gpr[reg::RSP] = w.data + 0x1f00;
    c.gpr[reg::RDX] = 0x10;
    c.set_rflags(0x202 | (rng.below(2) * fl::CF));
    c.mxcsr = 0x1f80;
    c
}

fn run(
    code: &[u8],
    stop: usize,
    data: &[u8],
    c: &mut CpuState,
    mode: Mode,
    cfg: Config,
) -> (Exit, Vec<u8>) {
    let w = testkit::window();
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + stop as u64);
    c.rip = w.code;
    // SAFETY: the code touches the window's data region only.
    let exit = unsafe { emu.run(c) };
    let mut out = vec![0u8; data.len()];
    // SAFETY: as above.
    unsafe { std::ptr::copy_nonoverlapping(w.data as *const u8, out.as_mut_ptr(), data.len()) };
    (exit, out)
}

/// What differs between the oracle's state a and the JIT's b: every GPR, XMM register and YMM
/// upper half, RFLAGS' arithmetic bits, MXCSR and RIP.
fn state_diff(a: &CpuState, b: &CpuState) -> String {
    let mut d = String::new();
    for k in 0..16 {
        if a.gpr[k] != b.gpr[k] {
            d += &format!("  r{k} {:#x} vs {:#x}\n", a.gpr[k], b.gpr[k]);
        }
        if a.xmm[k] != b.xmm[k] {
            d += &format!("  xmm{k} {:x?} vs {:x?}\n", a.xmm[k], b.xmm[k]);
        }
        if a.ymmh[k] != b.ymmh[k] {
            d += &format!("  ymmh{k} {:x?} vs {:x?}\n", a.ymmh[k], b.ymmh[k]);
        }
    }
    if (a.rflags() ^ b.rflags()) & fl::ARITH != 0 {
        d += &format!("  rflags {:#x} vs {:#x}\n", a.rflags(), b.rflags());
    }
    if a.mxcsr & !2 != b.mxcsr & !2 {
        d += &format!("  mxcsr {:#x} vs {:#x}\n", a.mxcsr, b.mxcsr);
    }
    if a.rip != b.rip {
        d += &format!("  rip {:#x} vs {:#x}\n", a.rip, b.rip);
    }
    d
}

/// `insts` in every config against the oracle from `seeds` starts, a fault expected when
/// `fault` (the interpreter helper, which takes the host fault as generated code does, is then
/// the oracle); the failures.
fn compare(what: &str, insts: &[String], seeds: u64, fault: bool) -> Vec<String> {
    let (code, at) = asm(insts);
    let stop = at[insts.len()];
    let (omode, ocfg) = if fault {
        (
            Mode::Jit,
            Config {
                interp_only: true,
                ..Config::default()
            },
        )
    } else {
        (Mode::Interp, Config::default())
    };
    let mut out = Vec::new();
    for seed in 0..seeds {
        let mut rng = Rng(0x7369_6d64 ^ seed.wrapping_mul(0x2545_f491));
        let mut data = Vec::new();
        let c0 = start(&mut rng, &mut data);
        let mut want = c0.clone();
        let (ew, mw) = run(&code, stop, &data, &mut want, omode, ocfg);
        if fault {
            assert_eq!(ew, Exit::Fault(Fault::PageFault), "{what}: oracle");
        } else {
            assert!(matches!(ew, Exit::Boundary(_)), "{what}: oracle {ew:?}");
        }
        for (name, cfg) in configs() {
            let mut c = c0.clone();
            let (e, m) = run(&code, stop, &data, &mut c, Mode::Jit, cfg);
            let mut d = state_diff(&want, &c);
            if e != ew {
                d += &format!("  exit {e:?} vs {ew:?}\n");
            }
            if !fault && m != mw {
                d += "  memory differs\n";
            }
            if !d.is_empty() {
                out.push(format!("{what} seed {seed} [{name}]:\n{d}"));
            }
        }
    }
    out
}

#[test]
fn long_kernels_match_the_interpreter() {
    let _g = setup();
    let l0 = BLOCK_LONG.load(Relaxed);
    let mut bad = Vec::new();
    for (n, seed) in [(100, 1), (140, 2), (200, 3), (256, 4), (300, 5)] {
        bad.extend(compare(
            &format!("kernel {n}/{seed}"),
            &kernel(n, seed),
            2,
            false,
        ));
    }
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    assert!(BLOCK_LONG.load(Relaxed) > l0, "no block went past 64");
}

/// Loads that fault at the unmapped address in RDX: VEX.256 and VEX.128 forms, legacy SSE, an
/// integer load.
const FAULTING: &[&str] = &[
    "vmovdqu (%rdx),%ymm3",
    "vpaddd (%rdx),%ymm2,%ymm4",
    "vmovdqu (%rdx),%xmm7",
    "movdqu (%rdx),%xmm5",
    "mov (%rdx),%ecx",
];

/// A fault at a load at positions 62-66 and near the end, each right after a flag producer and
/// a VEX.256 write that leaves an upper half unstored.
#[test]
fn faults_around_the_old_cut_report_the_interpreters_state() {
    let _g = setup();
    let mut bad = Vec::new();
    for (n, seed) in [(120, 7), (300, 8)] {
        let k = kernel(n, seed);
        for p in [62, 63, 64, 65, 66, n - 3, n - 1] {
            for (fi, f) in FAULTING.iter().enumerate() {
                let mut v = k.clone();
                v[p - 2] = "add $1,%r9d".into();
                v[p - 1] = format!("vpaddd %ymm{fi},%ymm{0},%ymm{0}", fi + 8);
                v[p] = f.to_string();
                bad.extend(compare(
                    &format!("kernel {n}/{seed} fault {f} at {p}"),
                    &v,
                    1,
                    true,
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
}

/// Offset of the YMM upper halves in the state x28 points at.
fn ymmh_off() -> i64 {
    std::mem::offset_of!(CpuState, ymmh) as i64
}

/// The upper-half accesses through x28 a word makes, as (load, offset): STR/LDR q (unsigned
/// offset), STUR/LDUR q, STP/LDP q (signed offset).
fn yaccess(w: u32) -> Vec<(bool, i64)> {
    if (w >> 5) & 31 != 28 {
        return Vec::new();
    }
    let load = w & 0x0040_0000 != 0;
    let v = match w & 0xffc0_0000 {
        0x3d80_0000 | 0x3dc0_0000 => vec![(load, ((w >> 10) & 0xfff) as i64 * 16)],
        0x3c80_0000 | 0x3cc0_0000 if (w >> 10) & 3 == 0 => {
            vec![(load, ((w << 11) as i32 >> 23) as i64)]
        }
        0xad00_0000 | 0xad40_0000 => {
            let off = ((w << 10) as i32 >> 25) as i64 * 16;
            vec![(load, off), (load, off + 16)]
        }
        _ => Vec::new(),
    };
    let (lo, hi) = (ymmh_off(), ymmh_off() + 256);
    v.into_iter()
        .filter(|&(_, o)| (lo..hi).contains(&o))
        .collect()
}

/// `code` at the window's start.
fn place(code: &[u8]) -> u64 {
    let w = testkit::window();
    // SAFETY: as in run
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    w.code
}

/// The block `off` bytes into `code` under `cfg`: (host words, guest end offset).
fn block(code: &[u8], off: usize, cfg: Config) -> (Vec<u32>, usize) {
    let base = place(code);
    let words = vmmate_x86::jit::block_words(cfg, base + off as u64).expect("block");
    let mut j = Jit::new(cfg);
    let (_, _, end) =
        vmmate_x86::jit::test_translate_size(&mut j, base + off as u64).expect("block");
    (words, (end - base) as usize)
}

/// A register-only AVX2 kernel of `n` instructions on YMM0-5 (all upper halves held by the
/// pool after their first use).
fn reg_kernel(n: usize) -> Vec<String> {
    let ops = ["vpaddd", "vpxor", "vpsubq", "vpand", "vpmaxsd", "vpor"];
    (0..n)
        .map(|k| {
            format!(
                "{} %ymm{},%ymm{},%ymm{}",
                ops[k % 6],
                k % 6,
                (k + 1) % 6,
                (k + 2) % 6
            )
        })
        .collect()
}

/// A 100-instruction AVX2 kernel is one block whose upper halves are loaded and stored at most
/// once each (none around 63-65); without the lever it is two blocks, the cut storing and the
/// next block reloading.
#[test]
fn a_long_kernel_is_one_block_without_a_flush_at_64() {
    let _g = setup();
    let (code, at) = asm(&reg_kernel(100));
    let mut report = Vec::new();
    for (name, cfg) in configs() {
        let (long, end) = block(&code, 0, cfg);
        assert!(
            end >= at[100],
            "[{name}] the block holds the whole kernel: {end}"
        );
        let off = Config {
            max_block_insts_simd: 0,
            ..cfg
        };
        let (cut, cend) = block(&code, 0, off);
        assert_eq!(
            cend, at[64],
            "[{name}] without the lever the block stops at 64"
        );
        let (tail, _) = block(&code, at[64], off);
        let mut seen = std::collections::HashMap::<(bool, i64), usize>::new();
        for w in &long {
            for a in yaccess(*w) {
                *seen.entry(a).or_default() += 1;
            }
        }
        let cut_acc: usize = cut.iter().chain(&tail).map(|w| yaccess(*w).len()).sum();
        let long_acc: usize = seen.values().sum();
        report.push(format!(
            "[{name}] before: {} + {} host words ({cut_acc} upper-half accesses), after: {} ({long_acc})",
            cut.len(),
            tail.len(),
            long.len()
        ));
        if cfg.avxq == vmmate_x86::jit::AVXQ_ALL {
            assert!(
                seen.values().all(|&c| c <= 1),
                "[{name}] an upper half stored or loaded twice: {seen:?}"
            );
            assert!(long_acc < cut_acc, "[{name}] {long_acc} vs {cut_acc}");
        }
    }
    eprintln!("{}", report.join("\n"));
}

/// 70 vector instructions and then integer ones: the block stops 16 past the last vector one;
/// x87 code or a call in the block keep it at 64.
#[test]
fn scalar_x87_and_call_code_keep_the_cut() {
    let _g = setup();
    let mut k = reg_kernel(70);
    k.extend((0..40).map(|j| format!("add $0x{:x},%r{}d", j, 8 + j % 4)));
    let (code, at) = asm(&k);
    for (name, cfg) in configs() {
        assert_eq!(block(&code, 0, cfg).1, at[86], "[{name}] scalar tail");
    }
    for extra in ["fld1; fstp %st(0)", "call 1f; 1: pop %rax"] {
        let mut k = vec![extra.to_string()];
        k.extend(reg_kernel(100));
        let (code, at) = asm(&k);
        for (name, cfg) in configs() {
            let end = block(&code, 0, cfg).1;
            assert!(
                end <= at[66],
                "[{name}] {extra}: block to {end}, 64 at {}",
                at[64]
            );
        }
    }
}

/// A long block past the host-code bound (test hook: 2 KiB) or with a branch out of reach
/// (test hook: 32 words) is given up and translated again at 64, and runs exactly.
#[test]
fn an_oversize_long_block_is_translated_again_at_64() {
    let _g = setup();
    let k = kernel(200, 11);
    let (code, at) = asm(&k);
    let mut bad = Vec::new();
    for what in ["host size", "branch reach"] {
        let g0 = BLOCK_LONG_GIVEUP.load(Relaxed);
        if what == "host size" {
            vmmate_x86::jit::set_block_host_max(2048);
        } else {
            vmmate_x86::jit::set_unit_fixup_reach(32);
        }
        for (name, cfg) in configs() {
            let end = block(&code, 0, cfg).1;
            assert_eq!(end, at[64], "[{name}] {what}");
        }
        bad.extend(compare(&format!("oversize ({what})"), &k, 1, false));
        let mut v = k.clone();
        v[150] = "vmovdqu (%rdx),%ymm3".into();
        bad.extend(compare(
            &format!("oversize ({what}) fault at 150"),
            &v,
            1,
            true,
        ));
        vmmate_x86::jit::set_block_host_max(0);
        vmmate_x86::jit::set_unit_fixup_reach(0);
        assert!(
            BLOCK_LONG_GIVEUP.load(Relaxed) > g0,
            "{what}: no long block given up"
        );
    }
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
}
