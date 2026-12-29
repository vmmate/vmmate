//! Benchmark: the same x86-64 kernels (oracle/kernels.s) under Rosetta 2 (inside
//! the oracle binary, and as runtime-generated code) and in
//! vmmate-x86 (interpreter, JIT with each TSO strategy), plus a native arm64 Rust baseline.
//!
//! `cargo run --release -p vmmate-x86 --example x86bench [reps]`
//!
//! Rosetta's numbers are recorded in `tests/golden/x86bench-rosetta.txt`
//! (`VMMATE_X86_GOLDEN=record`, with Rosetta): without Rosetta the recorded AOT time is the
//! comparison base and every emulator result must equal Rosetta's recorded result.

use std::time::Instant;

use vmmate_x86::jit::{Config, Tso, maskmov_switch};
use vmmate_x86::testkit::{self, Oracle, Snap};
use vmmate_x86::{CpuState, Emulator, Mode};

struct Kernel {
    name: &'static str,
    sym: &'static str,
    id: u32,
    /// Win64 args; bit 63 marks an offset into the data buffer.
    args: [u64; 4],
    buf: u32,
    unit: &'static str,
    units: f64,
}

const B: u64 = 1 << 63;

fn kernels() -> Vec<Kernel> {
    vec![
        Kernel {
            name: "intloop (ALU chain)",
            sym: "mvk_intloop",
            id: 0,
            args: [20_000_000, 0, 0, 0],
            buf: 0,
            unit: "Minsn/s",
            units: 20e6 * 11.0 / 1e6,
        },
        Kernel {
            name: "copy 1 MiB (8-byte ld/st loop)",
            sym: "mvk_copy",
            id: 1,
            args: [B, B | 0x10_0000, 0x10_0000, 0],
            buf: 0x20_0000,
            unit: "MB/s",
            units: 1.048576,
        },
        Kernel {
            name: "sse dst+=a*b (64K floats)",
            sym: "mvk_sse",
            id: 2,
            args: [B, B | 0x4_0000, B | 0x8_0000, 0x1_0000],
            buf: 0xc_0000,
            unit: "Mflop/s",
            units: 0.131072,
        },
        Kernel {
            name: "fib(27) (call/ret)",
            sym: "mvk_fib",
            id: 3,
            args: [27, 0, 0, 0],
            buf: 0,
            unit: "Mcall/s",
            units: 0.317811 * 2.0,
        },
        Kernel {
            name: "sieve 1M (bytes, branches)",
            sym: "mvk_sieve",
            id: 4,
            args: [B, 1_000_000, 0, 0],
            buf: 1_000_000,
            unit: "Mnum/s",
            units: 1.0,
        },
    ]
}

fn native(id: u32, buf: &mut [u8]) -> u64 {
    match id {
        0 => {
            let (mut a, mut d) = (0x9E37_79B9_7F4A_7C15u64, 1u64);
            for _ in 0..20_000_000u64 {
                a ^= a << 13;
                a ^= a >> 7;
                a = a.wrapping_add(d);
                d = d.wrapping_mul(31).wrapping_add(1);
                std::hint::black_box(&a);
            }
            a
        }
        1 => {
            let (dst, src) = buf.split_at_mut(0x10_0000);
            for (d, s) in dst
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<8>().0)
            {
                d.copy_from_slice(s);
            }
            std::hint::black_box(dst.as_ptr());
            0
        }
        2 => {
            // The f32 view of the buffer from its first 4-aligned byte (align_to: no assumption
            // about the allocator's alignment for a Vec<u8>); the buffer is kernel 2's
            // 0xc_0000 bytes plus 64 spare, so 0x3_0000 aligned floats always fit.
            // SAFETY: every bit pattern is a valid f32, and align_to only yields aligned,
            // in-bounds middle elements.
            let (_, f, _) = unsafe { buf.align_to_mut::<f32>() };
            let f = &mut f[..0x3_0000];
            for k in 0..0x1_0000 {
                f[k] += f[0x1_0000 + k] * f[0x2_0000 + k];
            }
            std::hint::black_box(f.as_ptr());
            0
        }
        3 => {
            fn fib(n: u64) -> u64 {
                if n < 2 {
                    n
                } else {
                    fib(std::hint::black_box(n - 1)) + fib(n - 2)
                }
            }
            fib(27)
        }
        _ => {
            let n = 1_000_000;
            buf[..n].fill(0);
            let mut c = 0;
            for i in 2..n {
                if buf[i] == 0 {
                    c += 1;
                    let mut j = i * i;
                    while j < n {
                        buf[j] = 1;
                        j += i;
                    }
                }
            }
            c
        }
    }
}

fn best(reps: u32, mut f: impl FnMut() -> u64) -> (u64, u64) {
    let mut b = u64::MAX;
    let mut r = 0;
    for _ in 0..reps {
        let t = Instant::now();
        r = f();
        b = b.min(t.elapsed().as_nanos() as u64);
    }
    (r, b)
}

fn main() {
    let reps: u32 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let _g = testkit::lock();
    let src = include_str!("../oracle/kernels.s");
    let obj = testkit::assemble(src).expect("assemble kernels");
    let w = testkit::window();
    // SAFETY: the window is ours under the lock.
    unsafe { std::ptr::copy_nonoverlapping(obj.text.as_ptr(), w.code as *mut u8, obj.text.len()) };
    let golden_env = std::env::var("VMMATE_X86_GOLDEN").unwrap_or_default();
    let mut oracle = if golden_env == "check" {
        None
    } else {
        Oracle::start()
    };
    let golden_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/x86bench-rosetta.txt");
    // kernel symbol -> (result, AOT ns, runtime-code ns) recorded from Rosetta
    let recorded: std::collections::HashMap<String, (u64, u64, u64)> =
        std::fs::read_to_string(&golden_path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                let num = |k: usize| f.get(k)?.split_once('=')?.1.parse::<u64>().ok();
                let res = u64::from_str_radix(f.get(1)?.strip_prefix("result=")?, 16).ok()?;
                Some((f.first()?.to_string(), (res, num(2)?, num(3)?)))
            })
            .collect();
    let record = golden_env == "record" && oracle.is_some();
    let mut record_lines = vec![format!(
        "# Rosetta 2 on this Mac: kernel, result, best ns of AOT-translated code and of runtime code ({reps} reps); recorded by x86bench"
    )];
    let mut mismatches = 0;
    if oracle.is_none() {
        eprintln!(
            "(no oracle: Rosetta times from {} ({} kernels))",
            golden_path.display(),
            recorded.len()
        );
    }
    let stack_top = w.data + testkit::DATA_MAX as u64 + 0x8_0000;
    // the jit runs take the engine's MASKMOVDQU default (on unless VMMATE_X86_MASKMOV=0)
    let jit = Config {
        maskmov_inline: maskmov_switch(),
        ..Config::default()
    };
    eprintln!(
        "(jit runs: maskmov_inline {}, as the engine with VMMATE_X86_MASKMOV as set)",
        jit.maskmov_inline
    );
    let modes: Vec<(&str, Mode, Config)> = vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, jit),
        (
            "jit tso=rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..jit
            },
        ),
        (
            "jit tso=rcpc+vec-fence",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                vec_fence: true,
                ..jit
            },
        ),
        (
            "jit tso=rcpc+vec-plain",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                vec_plain: true,
                ..jit
            },
        ),
        (
            "jit tso=acqrel",
            Mode::Jit,
            Config {
                tso: Tso::AcqRel,
                ..jit
            },
        ),
        (
            "jit tso=fence",
            Mode::Jit,
            Config {
                tso: Tso::Fence,
                ..jit
            },
        ),
        (
            "jit rcpc+all-mem",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                tso_stack_exempt: false,
                ..jit
            },
        ),
        // last: switching this thread to hardware TSO is sticky (needs the entitlement)
        (
            "jit tso=hardware",
            Mode::Jit,
            Config {
                tso: Tso::Hardware,
                ..jit
            },
        ),
        (
            "jit approx-nan",
            Mode::Jit,
            Config {
                exact_nan: false,
                ..jit
            },
        ),
    ];
    println!("| kernel | runner | result | best ms | rate | vs Rosetta AOT |");
    println!("|---|---|---|---|---|---|");
    for k in kernels() {
        let mut nbuf = vec![0u8; (k.buf as usize).max(16) + 64];
        if k.id == 2 {
            for (i, x) in nbuf.iter_mut().enumerate() {
                *x = (i % 251) as u8 & 0x3f;
            }
        }
        let (nr, nns) = best(reps, || native(k.id, &mut nbuf));
        let row = |runner: &str, result: u64, ns: u64, base: Option<u64>| {
            let rate = k.units / (ns as f64 / 1e9);
            let vs = base
                .map(|b| format!("{:.2}x", ns as f64 / b as f64))
                .unwrap_or_default();
            println!(
                "| {} | {runner} | {result:#x} | {:.3} | {rate:.0} {} | {vs} |",
                k.name,
                ns as f64 / 1e6,
                k.unit
            );
        };
        let aot = oracle
            .as_mut()
            .map(|o| o.bench_aot(k.id, k.args, k.buf, reps));
        let rec = recorded.get(k.sym).copied();
        let base = aot.map(|a| a.1).or(rec.map(|r| r.1));
        let want = aot.map(|a| a.0).or(rec.map(|r| r.0));
        row("native arm64 (Rust)", nr, nns, base);
        if let Some((r, ns)) = aot {
            row("Rosetta AOT", r, ns, base);
        } else if let Some((r, aot_ns, rt_ns)) = rec {
            row("Rosetta AOT (recorded)", r, aot_ns, base);
            row("Rosetta runtime code (recorded)", r, rt_ns, base);
        }
        // Rosetta's runtime-code path: the kernel bytes as generated code, called with a return
        // address that lands on the oracle's exit stub.
        if let Some(o) = oracle.as_mut() {
            let code = obj.func(k.sym);
            let data_len = testkit::DATA_MAX;
            let mut data = vec![0u8; data_len];
            if k.id == 2 {
                for (i, x) in data.iter_mut().enumerate().take(k.buf as usize) {
                    *x = (i % 251) as u8 & 0x3f;
                }
            }
            let rsp = w.data + data_len as u64 - 0x1000;
            let ret = w.code + code.len() as u64;
            data[data_len - 0x1000..data_len - 0x1000 + 8].copy_from_slice(&ret.to_le_bytes());
            let mut s = Snap {
                rflags: 0x202,
                mxcsr: 0x1f80,
                ..Snap::default()
            };
            s.gpr[4] = rsp;
            let regs = [1usize, 2, 8, 9];
            for (n, a) in k.args.iter().enumerate() {
                s.gpr[regs[n]] = if a >> 63 != 0 { w.data + (a & !B) } else { *a };
            }
            let (snap, _, ns) = o.bench(code, &data, &s, reps);
            row("Rosetta (runtime code)", snap.gpr[0], ns, base);
            if let Some((r, aot_ns)) = aot {
                record_lines.push(format!("{} result={r:x} aot_ns={aot_ns} rt_ns={ns}", k.sym));
            }
        }
        for (mname, mode, cfg) in &modes {
            if *mode == Mode::Interp && reps > 2 && k.id != 1 && k.id != 2 {
                // the interpreter is ~100x slower: one rep is enough
            }
            if cfg.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
                eprintln!("(hardware TSO unavailable: the tso=hardware row runs plain accesses)");
            }
            let mut emu = Emulator::with_config(*mode, *cfg);
            let f = w.code + obj.sym(k.sym) as u64;
            let args: Vec<u64> = k
                .args
                .iter()
                .map(|a| if a >> 63 != 0 { w.data + (a & !B) } else { *a })
                .collect();
            if k.id == 2 {
                // SAFETY: data window owned under the lock.
                unsafe {
                    for i in 0..k.buf as u64 {
                        *((w.data + i) as *mut u8) = (i % 251) as u8 & 0x3f;
                    }
                }
            }
            let r = if *mode == Mode::Interp { 1 } else { reps };
            let (res, ns) = best(r, || {
                let mut cpu = CpuState::new();
                // SAFETY: kernels only touch the window (code, buffers, stack).
                unsafe {
                    emu.call_win64(&mut cpu, f, &args, stack_top)
                        .expect("kernel faulted")
                }
            });
            row(mname, res, ns, base);
            if want.is_some_and(|w| w != res) {
                eprintln!(
                    "  MISMATCH {} / {mname}: result {res:#x}, Rosetta {:#x}",
                    k.name,
                    want.unwrap_or(0)
                );
                mismatches += 1;
            }
            if let Some(st) = emu.jit_stats() {
                eprintln!("  {} / {mname}: {st:?}", k.name);
            }
        }
    }
    if record {
        std::fs::write(&golden_path, record_lines.join("\n") + "\n").expect("write baseline");
        eprintln!("recorded {}", golden_path.display());
    }
    if mismatches > 0 {
        eprintln!("{mismatches} results differ from Rosetta's");
        std::process::exit(1);
    }
}
